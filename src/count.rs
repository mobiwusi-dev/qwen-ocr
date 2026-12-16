//! `count` 子命令：本地图片 → 文本检测计数服务（纯 HTTP，只数文字框，不识别文字）。
//!
//! 与 ocr/review 无关：不调大模型、不产标注框，给消费方一个「这帧有多少文字」的
//! 参考数字（比如文字过密的帧是否值得继续识别）。服务契约：
//! `POST {base}/v1/detect/batch`，`multipart/form-data` 多个 `files` 字段，请求头
//! `X-API-Key`；单批 ≤ 32 张 / ≤ 64MB；坏帧会让整批失败（400/413，`detail` 带序号）。
//!
//! 凭据走环境变量（宿主按插件凭证声明注入）：
//!   TEXT_DETECT_API_URL   服务地址（协议 + 主机，如 http://host）
//!   TEXT_DETECT_API_KEY   X-API-Key
//!
//! stdout 约定与其它子命令一致：`<stem> ok <count>` / `<stem> fail <reason>`，收尾
//! `summary done= failed= skipped= in=0 out=0`。结果文件（--out）：
//! `{ "items": [{ "image", "count", "width", "height" }], "failed": [{ "image", "reason" }] }`

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// 单批张数 / 总字节上限（服务端硬限制，超限整批 413）
const MAX_BATCH_COUNT: usize = 32;
const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
/// 瞬时错误（503 server_busy / model_not_ready、429、网络抖动）的最多尝试次数
const MAX_ATTEMPTS: usize = 3;
/// 服务在海外：连接给 30s，单次请求（含排队 + 推理）给 5 分钟——宁可等，不要误判超时
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
/// 在途批次数（服务端建议调用方并发 4~8；计数很快，2 足够）
const DEFAULT_CONCURRENCY: usize = 2;
/// 整批失败里「个别坏帧」的错误码：逐帧重发，坏帧只记自己
const BAD_IMAGE_CODES: [&str; 4] = ["empty_image", "invalid_image", "image_too_large", "image_too_large_pixels"];
/// 整批超限的错误码：对半拆批重发
const SPLIT_CODES: [&str; 2] = ["batch_size_exceeded", "batch_too_large"];

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn log(text: &str) {
    crate::log(text);
}

struct Detector {
    base_url: String,
    api_key: String,
    client: reqwest::blocking::Client,
}

/// 一次请求的结局：可重试 / 不可重试（带服务端错误码）
enum PostError {
    Transient(String),
    Fatal { message: String, code: Option<String> },
}

struct Frame {
    stem: String,
    path: PathBuf,
}

/// 一批的产出：数出来的帧 + 数不出来的帧（带原因）；systemic = 整批级故障（鉴权、服务不可用）
#[derive(Default)]
struct BatchOutcome {
    items: Vec<Value>,
    failed: Vec<(String, String)>,
    systemic: Option<String>,
}

impl Detector {
    fn from_env() -> Result<Self> {
        let base_url = env("TEXT_DETECT_API_URL")
            .ok_or_else(|| anyhow!("未配置文本检测服务地址（插件凭证 TEXT_DETECT_API_URL）"))?;
        let api_key = env("TEXT_DETECT_API_KEY")
            .ok_or_else(|| anyhow!("缺少文本检测 API key（插件凭证 TEXT_DETECT_API_KEY）"))?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            client: reqwest::blocking::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()
                .map_err(|e| anyhow!("HTTP 客户端初始化失败：{e}"))?,
        })
    }

    /// 发一次请求（瞬时错误退避重试）。files = (上传文件名, 图片字节)
    fn post(&self, path: &str, field: &'static str, files: &[(String, Vec<u8>)], query: &str) -> Result<Value, PostError> {
        for attempt in 0..MAX_ATTEMPTS {
            let outcome = self.try_post(path, field, files, query);
            if matches!(outcome, Err(PostError::Transient(_))) && attempt + 1 < MAX_ATTEMPTS {
                std::thread::sleep(Duration::from_secs(1u64 << attempt));
                continue;
            }
            return outcome;
        }
        unreachable!("重试循环必然返回")
    }

    fn try_post(&self, path: &str, field: &'static str, files: &[(String, Vec<u8>)], query: &str) -> Result<Value, PostError> {
        let mut form = reqwest::blocking::multipart::Form::new();
        for (name, bytes) in files {
            form = form.part(
                field,
                reqwest::blocking::multipart::Part::bytes(bytes.clone())
                    .file_name(name.clone())
                    .mime_str("application/octet-stream")
                    .expect("固定 mime 字符串必然合法"),
            );
        }
        let response = self
            .client
            .post(format!("{}{path}?{query}", self.base_url))
            .header("X-API-Key", &self.api_key)
            .multipart(form)
            .send()
            .map_err(|error| PostError::Transient(format!("HTTP 请求失败：{error}")))?;
        let status = response.status();
        let body = response.text().unwrap_or_default();
        if status.is_success() {
            return serde_json::from_str(&body).map_err(|_| PostError::Transient("HTTP 响应不是合法 JSON".into()));
        }
        let parsed: Option<Value> = serde_json::from_str(&body).ok();
        let code = parsed.as_ref().and_then(|value| value["code"].as_str()).map(str::to_string);
        let detail = parsed
            .as_ref()
            .and_then(|value| value["detail"].as_str())
            .map(str::to_string)
            .unwrap_or_else(|| body.chars().take(200).collect());
        if status.as_u16() == 429 || status.as_u16() >= 500 {
            return Err(PostError::Transient(format!("HTTP {} {detail}", status.as_u16())));
        }
        if status.as_u16() == 401 {
            return Err(PostError::Fatal {
                message: "HTTP 401：文本检测服务鉴权失败（检查插件凭证里的密钥）".into(),
                code,
            });
        }
        Err(PostError::Fatal { message: format!("HTTP {} {detail}", status.as_u16()), code })
    }

    /// 数一批：读不出图的帧单独记失败；整批被一帧坏图拖垮时逐帧重发；整批超限时对半拆
    fn detect(&self, files: &[Frame], query: &str) -> BatchOutcome {
        let mut outcome = BatchOutcome::default();
        let mut payloads: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
        for frame in files {
            let upload_name = frame
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("{}.jpg", frame.stem));
            match fs::read(&frame.path) {
                Ok(bytes) => payloads.push((upload_name, bytes)),
                Err(error) => outcome.failed.push((frame.stem.clone(), format!("读图失败：{error}"))),
            }
        }
        if payloads.is_empty() {
            return outcome;
        }
        match self.post("/v1/detect/batch", "files", &payloads, query) {
            Ok(body) => {
                outcome.items = items_of_batch(&body, files);
                let counted: Vec<&str> = outcome.items.iter().filter_map(|item| item["image"].as_str()).collect();
                for (name, _) in &payloads {
                    let stem = stem_of(name);
                    if !counted.contains(&stem.as_str()) {
                        outcome.failed.push((stem, "服务没有返回这一帧的结果".into()));
                    }
                }
            }
            Err(PostError::Transient(message)) => {
                outcome.systemic = Some(message.clone());
                outcome.failed = payloads.iter().map(|(name, _)| (stem_of(name), message.clone())).collect();
            }
            Err(PostError::Fatal { message, code }) => match code.as_deref() {
                Some(code) if BAD_IMAGE_CODES.contains(&code) => {
                    // 整批因个别坏帧被拒：逐帧重发，坏帧只记自己
                    for (name, bytes) in &payloads {
                        let stem = stem_of(name);
                        match self.post("/v1/detect", "file", std::slice::from_ref(&(name.clone(), bytes.clone())), query) {
                            Ok(body) => outcome.items.push(json!({ "image": stem, "count": count_of(&body), "width": body["width"], "height": body["height"] })),
                            Err(PostError::Transient(reason)) | Err(PostError::Fatal { message: reason, .. }) => outcome.failed.push((stem, reason)),
                        }
                    }
                }
                Some(code) if SPLIT_CODES.contains(&code) && files.len() > 1 => {
                    let (head, tail) = files.split_at(files.len() / 2);
                    for part in [head, tail] {
                        let mut sub = self.detect(part, query);
                        outcome.items.append(&mut sub.items);
                        outcome.failed.append(&mut sub.failed);
                        if outcome.systemic.is_none() {
                            outcome.systemic = sub.systemic;
                        }
                    }
                }
                _ => {
                    outcome.systemic = Some(message.clone());
                    outcome.failed = payloads.iter().map(|(name, _)| (stem_of(name), message.clone())).collect();
                }
            },
        }
        outcome
    }
}

/// 上传文件名 → 帧 stem（去扩展名）
fn stem_of(upload_name: &str) -> String {
    Path::new(upload_name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| upload_name.to_string())
}

fn count_of(body: &Value) -> u64 {
    body["count"].as_u64().unwrap_or(0)
}

/// 批量响应的 items → 结果数组。服务端保证 items 按上传顺序排列，按 index 对回帧
/// （filename 只作日志/排查用，不参与匹配）；越界序号丢弃
fn items_of_batch(body: &Value, files: &[Frame]) -> Vec<Value> {
    body["items"]
        .as_array()
        .map(|items| items.iter().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            let index = entry["index"].as_u64().and_then(|index| usize::try_from(index).ok())?;
            let frame = files.get(index)?;
            Some(json!({ "image": frame.stem, "count": count_of(entry), "width": entry["width"], "height": entry["height"] }))
        })
        .collect()
}

/// 按服务端上限切批：返回每批的 [start, end) 下标区间（单帧自身超限也独占一批，由服务端判错）
fn plan_batches(sizes: &[usize]) -> Vec<(usize, usize)> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (index, &size) in sizes.iter().enumerate() {
        let count = index - start;
        if count >= MAX_BATCH_COUNT || (count > 0 && bytes + size > MAX_BATCH_BYTES) {
            batches.push((start, index));
            start = index;
            bytes = 0;
        }
        bytes += size;
    }
    if start < sizes.len() {
        batches.push((start, sizes.len()));
    }
    batches
}

/// query 串：只要数量（不返回框坐标）；max_side / box_thresh 仅在显式传参时带上
fn query_string(box_thresh: Option<f64>, max_side: Option<u32>) -> String {
    let mut query = String::from("return_boxes=false");
    if let Some(value) = box_thresh {
        query.push_str(&format!("&box_thresh={value}"));
    }
    if let Some(value) = max_side {
        query.push_str(&format!("&max_side={value}"));
    }
    query
}

/// `count` 子命令入口（参数解析沿用 crate::Args：--images-dir --out --report
/// [--images a,b,c] [--box-thresh 0.55] [--max-side 960] [--concurrency 2]）
pub(crate) fn run_count(args: &crate::Args) -> Result<crate::Summary> {
    let images_dir = PathBuf::from(args.require("images-dir")?);
    let out = PathBuf::from(args.require("out")?);
    let report = PathBuf::from(args.require("report")?);
    let box_thresh = args
        .optional("box-thresh")
        .map(|value| value.parse::<f64>())
        .transpose()
        .map_err(|_| anyhow!("--box-thresh 不是数字"))?;
    let max_side = args
        .optional("max-side")
        .map(|value| value.parse::<u32>())
        .transpose()
        .map_err(|_| anyhow!("--max-side 不是整数"))?;
    let concurrency = args
        .optional("concurrency")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_CONCURRENCY)
        .clamp(1, 8);

    let mut summary = crate::Summary::default();
    let stems: Vec<String> = match args.optional("images") {
        Some(only) => only.split(',').map(|stem| stem.trim()).filter(|stem| !stem.is_empty()).map(str::to_string).collect(),
        None => crate::list_images(&images_dir, None)?,
    };
    let mut frames: Vec<Frame> = Vec::with_capacity(stems.len());
    for stem in stems {
        match crate::find_image(&images_dir, &stem) {
            Some(path) => frames.push(Frame { stem, path }),
            None => {
                log(&format!("{stem} fail 找不到图片"));
                summary.failed.push((stem, "找不到图片".into()));
            }
        }
    }
    if frames.is_empty() {
        anyhow::bail!("没有可计数的图片：{}", images_dir.display());
    }

    let detector = Detector::from_env()?;
    log(&format!("count service={}", detector.base_url));
    let sizes: Vec<usize> = frames.iter().map(|frame| fs::metadata(&frame.path).map(|meta| meta.len() as usize).unwrap_or(0)).collect();
    let batches = plan_batches(&sizes);
    let query = query_string(box_thresh, max_side);

    // 小并发跑批：每个线程领一批、发一批；逐帧结果行在一批完成后输出
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, BatchOutcome)>> = Mutex::new(Vec::with_capacity(batches.len()));
    std::thread::scope(|scope| {
        for _ in 0..concurrency.min(batches.len()) {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::SeqCst);
                let Some(&(start, end)) = batches.get(index) else { return };
                let outcome = detector.detect(&frames[start..end], &query);
                for item in &outcome.items {
                    log(&format!("{} ok {}", item["image"].as_str().unwrap_or_default(), item["count"]));
                }
                for (stem, reason) in &outcome.failed {
                    log(&format!("{stem} fail {reason}"));
                }
                results.lock().expect("结果锁").push((index, outcome));
            });
        }
    });
    let mut ordered = results.into_inner().expect("结果锁");
    ordered.sort_by_key(|(index, _)| *index);

    let mut items: Vec<Value> = Vec::new();
    let mut systemic: Option<String> = None;
    for (_, outcome) in ordered {
        if systemic.is_none() {
            systemic = outcome.systemic;
        }
        summary.done += outcome.items.len();
        items.extend(outcome.items);
        summary.failed.extend(outcome.failed);
    }
    // 一帧都没数出来且是整批级故障（密钥无效 / 服务不可用）：整次失败，别把「全失败」
    // 伪装成一份可用的结果文件；个别帧坏图只进 failed
    if items.is_empty() {
        if let Some(reason) = systemic {
            anyhow::bail!("{reason}");
        }
        anyhow::bail!("全部 {} 帧计数失败：{}", summary.failed.len(), summary.failed.first().map(|(_, reason)| reason.as_str()).unwrap_or("服务没有返回结果"));
    }

    let out_value = json!({ "producer": crate::PRODUCER, "items": items, "failed": summary.to_value()["failed"].clone() });
    crate::write_json(&out, &out_value)?;
    crate::write_json(&report, &summary.to_value())?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stem: &str) -> Frame {
        Frame { stem: stem.into(), path: PathBuf::from(format!("{stem}.jpg")) }
    }

    #[test]
    fn batches_respect_count_and_byte_limits() {
        assert_eq!(plan_batches(&[]), Vec::<(usize, usize)>::new());
        assert_eq!(plan_batches(&[10; 33]), vec![(0, 32), (32, 33)]);
        // 字节上限：3 张 30MB 一批，第 4 张另起一批
        let mb = 1024 * 1024;
        assert_eq!(plan_batches(&[30 * mb, 30 * mb, 30 * mb, 30 * mb]), vec![(0, 2), (2, 4)]);
        // 单帧自身超限也独占一批（交给服务端判错）
        assert_eq!(plan_batches(&[70 * mb, 1]), vec![(0, 1), (1, 2)]);
    }

    #[test]
    fn batch_items_map_back_by_upload_order() {
        let files = [frame("F000001"), frame("F000002"), frame("F000003")];
        let body = json!({ "items": [
            { "index": 0, "filename": "F000001.jpg", "count": 0, "width": 1280, "height": 720, "boxes": null },
            { "index": 2, "filename": "F000003.jpg", "count": 3, "width": 1280, "height": 720, "boxes": null }
        ]});
        let items = items_of_batch(&body, &files);
        assert_eq!(items.len(), 2, "越界/缺失序号不凭空造结果");
        assert_eq!(items[0]["image"], "F000001");
        assert_eq!(items[1]["image"], "F000003");
        assert_eq!(items[1]["count"], 3);
    }

    #[test]
    fn query_only_asks_for_count_unless_overridden() {
        assert_eq!(query_string(None, None), "return_boxes=false");
        assert_eq!(query_string(Some(0.6), Some(960)), "return_boxes=false&box_thresh=0.6&max_side=960");
        assert_eq!(stem_of("F000001.jpg"), "F000001");
    }
}
