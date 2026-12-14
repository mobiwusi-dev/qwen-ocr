//! qwen-ocr 附件入口。CLI 只认「图片目录」，不含视频/帧语义（跨项目通用）。
//!
//! 子命令：
//!   ocr    --images-dir D --out-dir D --report F [--images a,b] [--concurrency N] [--prompt-file F]
//!   review --images-dir D --boxes-dir D --out-dir D --report F [--images a,b] [--concurrency N(3)] [--prompt-file F]
//!   pack   --images-dir D --out-dir D [--max-width 960] [--quality 70]
//!   scene  --images-dir D --image a --out F --report R [--prompt-file F]（单帧 VLM 分类场景类型）
//!
//! --prompt-file：提示词外置（调用方优化措辞不必重新发版附件）。ocr = 纯文本；
//! review = 模板，占位符 {width} {height} {items}（缺 {items} 回落内置默认）；
//! scene = 纯文本。读失败/空白回落内置默认并 stderr 提示，不 fail。
//!
//! stdout 进度行：`<stem> ok <N>` / `<stem> skip` / `<stem> fail <reason>`，
//! 开跑先来一行 `config ocr_model=<..> vlm_model=<..>`（当前生效模型，面板展示用），
//! 结尾 `summary done=N failed=N skipped=N in=<入token> out=<出token>`；
//! 报告 JSON {done, failed:[{image,reason}], skipped, usage:{input_tokens, output_tokens}}。
//! 退出码：usage=1 read=2 decode=3 api=4 write=5；stderr 行 `qwen-ocr: <message> (<code>)`。

mod api;
mod merge;

use anyhow::{anyhow, Result};
use base64::Engine as _;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const EXIT_USAGE: u8 = 1;
const EXIT_READ: u8 = 2;
const EXIT_DECODE: u8 = 3;
const EXIT_API: u8 = 4;
const EXIT_WRITE: u8 = 5;

fn fail(code: u8, message: &str) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "qwen-ocr: {message} ({code})");
    ExitCode::from(code)
}

fn log(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
}

// ── CLI ──────────────────────────────────────────────────────────────────────

struct Args(std::collections::HashMap<String, String>);

impl Args {
    fn parse(argv: &[String]) -> Result<Self> {
        let mut map = std::collections::HashMap::new();
        let mut index = 0;
        while index < argv.len() {
            let token = &argv[index];
            if !token.starts_with("--") {
                anyhow::bail!("无法识别的参数：{token}");
            }
            let next = argv.get(index + 1);
            if let Some(value) = next.filter(|v| !v.starts_with("--")) {
                map.insert(token[2..].to_string(), value.clone());
                index += 2;
            } else {
                map.insert(token[2..].to_string(), String::new());
                index += 1;
            }
        }
        Ok(Args(map))
    }

    fn require(&self, name: &str) -> Result<&str> {
        self.0
            .get(name)
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("缺少 --{name}"))
    }

    fn optional(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(|s| s.as_str()).filter(|s| !s.is_empty())
    }
}

fn list_images(images_dir: &Path, only: Option<&str>) -> Result<Vec<String>> {
    let mut stems: Vec<String> = fs::read_dir(images_dir)
        .map_err(|e| anyhow!("读图片目录失败 {}: {e}", images_dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            let lower = name.to_lowercase();
            lower.ends_with(".jpg") || lower.ends_with(".jpeg") || lower.ends_with(".png") || lower.ends_with(".webp")
        })
        .map(|name| {
            let stem = name
                .strip_suffix(".jpg")
                .or_else(|| name.strip_suffix(".jpeg"))
                .or_else(|| name.strip_suffix(".png"))
                .or_else(|| name.strip_suffix(".webp"))
                .unwrap_or(&name);
            stem.to_string()
        })
        .collect();
    stems.sort();
    if let Some(only) = only {
        let filter: std::collections::HashSet<&str> = only.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        stems.retain(|stem| filter.contains(stem.as_str()));
    }
    Ok(stems)
}

fn find_image(images_dir: &Path, stem: &str) -> Option<PathBuf> {
    for ext in [".jpg", ".jpeg", ".png", ".webp"] {
        let path = images_dir.join(format!("{stem}{ext}"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn image_size(path: &Path) -> Result<(i64, i64)> {
    let reader = image::ImageReader::open(path).map_err(|e| anyhow!("打开图片失败：{e}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| anyhow!("读取图片尺寸失败：{e}"))?;
    Ok((width as i64, height as i64))
}

fn write_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

fn read_result(path: &Path) -> Option<serde_json::Value> {
    fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok())
}

/// 产物来源版本戳：ocr/review/scene 的结果 JSON 内嵌 "producer": "qwen-ocr/<ver>"。
/// 断点续跑的 skip 只在 producer 与当前二进制一致时成立——附件升级（产物字段面
/// 可能变化）自动视为缓存失效重算，调用方不必清目录。宁可过度失效（多算一次）
/// 不可失效不足（旧 schema 被原样读回）。
const PRODUCER: &str = concat!("qwen-ocr/", env!("CARGO_PKG_VERSION"));

/// 读结果文件并校验来源：文件缺失 / 非法 JSON / producer 不匹配（旧版本所写或
/// 无此键的上一代产物）→ None，调用方按需重算
fn read_compatible_result(path: &Path) -> Option<serde_json::Value> {
    let value = read_result(path)?;
    if value["producer"].as_str() == Some(PRODUCER) {
        Some(value)
    } else {
        None
    }
}

/// 读取 --prompt-file 覆盖文本：读失败/空白 → None（回落 env/内置默认）并 stderr 提示，
/// 不 fail——提示词优化的安全网（坏文件不至于打断整条流水线）
fn read_prompt_file(path: &str) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            log(&format!("prompt-file {path}"));
            Some(text)
        }
        Ok(_) => {
            let _ = writeln!(std::io::stderr(), "qwen-ocr: 提示词文件为空，回落默认 ({path})");
            None
        }
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "qwen-ocr: 读提示词文件失败 {err}，回落默认 ({path})");
            None
        }
    }
}

// ── ocr ──────────────────────────────────────────────────────────────────────

fn run_ocr(args: &Args) -> Result<Summary> {
    let images_dir = PathBuf::from(args.require("images-dir")?);
    let out_dir = PathBuf::from(args.require("out-dir")?);
    let report = PathBuf::from(args.require("report")?);
    let concurrency: usize = args.optional("concurrency").and_then(|v| v.parse().ok()).unwrap_or(3).clamp(1, 16);
    fs::create_dir_all(&out_dir)?;

    let cfg = api::ApiConfig::from_env()?;
    log_config(&cfg);
    // 提示词优先级：--prompt-file > env QWEN_OCR_TEXT_PROMPT > 内置默认；文件读一次传引用进线程
    let ocr_prompt = args
        .optional("prompt-file")
        .and_then(read_prompt_file)
        .or_else(api::ocr_text_prompt);
    let stems = list_images(&images_dir, args.optional("images"))?;
    let mut summary = Summary::default();

    let queue = std::sync::Mutex::new(Vec::from_iter(stems.iter().cloned()));
    let failed = std::sync::Mutex::new(Vec::new());
    let usage = std::sync::Mutex::new(api::Usage::default());
    std::thread::scope(|scope| {
        for _ in 0..concurrency {
            scope.spawn(|| loop {
                let stem = {
                    let mut guard = queue.lock().unwrap();
                    guard.pop()
                };
                let Some(stem) = stem else { break };

                let out_path = out_dir.join(format!("{stem}.json"));
                if read_compatible_result(&out_path).is_some() {
                    log(&format!("{stem} skip"));
                    continue;
                }
                let Some(image_path) = find_image(&images_dir, &stem) else {
                    failed.lock().unwrap().push((stem.clone(), "image not found".into()));
                    log(&format!("{stem} fail image not found"));
                    continue;
                };
                match ocr_one(&cfg, &image_path, ocr_prompt.as_deref()) {
                    Ok((boxes, used)) => {
                        *usage.lock().unwrap() += used;
                        let value = serde_json::json!({ "producer": PRODUCER, "image": stem, "boxes": boxes });
                        if let Err(err) = write_json(&out_path, &value) {
                            failed.lock().unwrap().push((stem.clone(), err.to_string()));
                            log(&format!("{stem} fail {err}"));
                            continue;
                        }
                        log(&format!("{stem} ok {}", boxes.len()));
                    }
                    Err(err) => {
                        failed.lock().unwrap().push((stem.clone(), err.to_string()));
                        log(&format!("{stem} fail {err}"));
                    }
                }
            });
        }
    });

    let done = stems.len() - failed.lock().unwrap().len();
    summary.done = done;
    summary.failed = failed.into_inner().unwrap();
    summary.skipped = 0;
    summary.usage = usage.into_inner().unwrap();
    write_json(&report, &summary.to_value())?;
    Ok(summary)
}

/// 一次图片 OCR：读盘 → base64 → API → 8 点转 bbox（口径见 merge）
fn ocr_one(cfg: &api::ApiConfig, image_path: &Path, text_prompt: Option<&str>) -> Result<(Vec<merge::Box>, api::Usage)> {
    let bytes = fs::read(image_path).map_err(|e| anyhow!("读图失败：{e}"))?;
    let (width, height) = image_size(image_path)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let (words, usage) = api::call_ocr(cfg, &b64, text_prompt)?;
    let mut boxes = Vec::new();
    for word in words {
        let Some(bbox) = merge::polygon_to_bbox(&word.location, width, height) else {
            continue;
        };
        let polygon: Vec<i64> = word.location.iter().map(|v| v.round() as i64).collect();
        boxes.push(merge::Box {
            text: word.text,
            bbox,
            polygon,
            is_subtitle: false,
            source: merge::OCR_SOURCE.into(),
            confidence: None,
        });
    }
    Ok((boxes, usage))
}

// ── review ───────────────────────────────────────────────────────────────────

fn run_review(args: &Args) -> Result<Summary> {
    let images_dir = PathBuf::from(args.require("images-dir")?);
    let boxes_dir = PathBuf::from(args.require("boxes-dir")?);
    let out_dir = PathBuf::from(args.require("out-dir")?);
    let report = PathBuf::from(args.require("report")?);
    // 与 ocr 同款的并发闸：VLM 逐帧复核原来是一帧一帧串行调，帧数多时是整条链的大头
    let concurrency: usize = args
        .optional("concurrency")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
        .clamp(1, 16);
    fs::create_dir_all(&out_dir)?;

    let cfg = api::ApiConfig::from_env()?;
    log_config(&cfg);
    // 覆盖模板读一次传引用（缺 {items} 占位符时 build_review_prompt_from 回落内置默认）
    let review_template = args.optional("prompt-file").and_then(read_prompt_file);
    let stems = list_images(&images_dir, args.optional("images"))?;
    let mut summary = Summary::default();

    let queue = std::sync::Mutex::new(Vec::from_iter(stems.iter().cloned()));
    let failed: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
    let usage = std::sync::Mutex::new(api::Usage::default());
    let done = std::sync::atomic::AtomicUsize::new(0);
    let skipped = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..concurrency {
            scope.spawn(|| loop {
                let stem = {
                    let mut guard = queue.lock().unwrap();
                    guard.pop()
                };
                let Some(stem) = stem else { break };

                let out_path = out_dir.join(format!("{stem}.json"));
                if read_compatible_result(&out_path).is_some() {
                    skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    log(&format!("{stem} skip"));
                    continue;
                }
                // boxes 输入同样校验 producer：旧版 ocr 产物不作数（字段面可能不同），
                // 报 missing 让上游重跑该帧的 ocr
                let Some(ocr) = read_compatible_result(&boxes_dir.join(format!("{stem}.json"))) else {
                    failed.lock().unwrap().push((stem.clone(), "ocr result missing".into()));
                    log(&format!("{stem} fail ocr result missing"));
                    continue;
                };
                let Some(image_path) = find_image(&images_dir, &stem) else {
                    failed.lock().unwrap().push((stem.clone(), "image not found".into()));
                    log(&format!("{stem} fail image not found"));
                    continue;
                };
                let boxes: Vec<merge::Box> = serde_json::from_value(ocr["boxes"].clone()).unwrap_or_default();
                match review_one(&cfg, &image_path, boxes, review_template.as_deref()) {
                    Ok((outcome, used)) => {
                        *usage.lock().unwrap() += used;
                        let value = serde_json::json!({
                            "producer": PRODUCER,
                            "image": stem,
                            "boxes": outcome.boxes,
                            "light": outcome.light,
                            "mohu": outcome.mohu,
                            "tiny_or_angle": outcome.tiny_or_angle,
                        });
                        if let Err(err) = write_json(&out_path, &value) {
                            failed.lock().unwrap().push((stem.clone(), err.to_string()));
                            log(&format!("{stem} fail {err}"));
                            continue;
                        }
                        done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        log(&format!("{stem} ok"));
                    }
                    Err(err) => {
                        failed.lock().unwrap().push((stem.clone(), err.to_string()));
                        log(&format!("{stem} fail {err}"));
                    }
                }
            });
        }
    });

    summary.done = done.into_inner();
    summary.failed = failed.into_inner().unwrap();
    summary.skipped = skipped.into_inner();
    summary.usage = usage.into_inner().unwrap();
    write_json(&report, &summary.to_value())?;
    Ok(summary)
}

fn review_one(
    cfg: &api::ApiConfig,
    image_path: &Path,
    boxes: Vec<merge::Box>,
    template: Option<&str>,
) -> Result<(merge::ReviewOutcome, api::Usage)> {
    let (width, height) = image_size(image_path)?;
    let bytes = fs::read(image_path).map_err(|e| anyhow!("读图失败：{e}"))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let prompt = merge::build_review_prompt_from(template, width, height, &boxes);
    let (content, usage) = api::call_vlm(cfg, &prompt, &b64)?;
    let verdict = merge::extract_json(&content)?;
    Ok((merge::merge_review(boxes, &verdict, width, height), usage))
}

// ── pack ─────────────────────────────────────────────────────────────────────

fn run_pack(args: &Args) -> Result<Summary> {
    let images_dir = PathBuf::from(args.require("images-dir")?);
    let out_dir = PathBuf::from(args.require("out-dir")?);
    let max_width: u32 = args.optional("max-width").and_then(|v| v.parse().ok()).unwrap_or(960);
    let quality: u8 = args.optional("quality").and_then(|v| v.parse().ok()).unwrap_or(70);
    fs::create_dir_all(&out_dir)?;

    let stems = list_images(&images_dir, args.optional("images"))?;
    let mut summary = Summary::default();
    for stem in &stems {
        let Some(image_path) = find_image(&images_dir, stem) else {
            anyhow::bail!("找不到图片：{stem}");
        };
        let img = image::ImageReader::open(&image_path)
            .map_err(|e| anyhow!("打开图片失败：{e}"))?
            .decode()
            .map_err(|e| anyhow!("解码图片失败：{e}"))?;
        let scaled = if img.width() > max_width {
            let ratio = max_width as f32 / img.width() as f32;
            let height = ((img.height() as f32 * ratio).round() as u32).max(1);
            img.resize_exact(max_width, height, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        let mut jpeg = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality);
        scaled.write_with_encoder(encoder).map_err(|e| anyhow!("编码 JPEG 失败：{e}"))?;
        let data_url = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg));
        fs::write(out_dir.join(format!("{stem}.txt")), data_url)?;
        summary.done += 1;
        log(&format!("{stem} ok"));
    }
    log(&format!("summary done={} failed=0 skipped=0", summary.done));
    Ok(summary)
}

// ── scene ─────────────────────────────────────────────────────────────────────

/// 单帧 VLM 场景分类：读图 → qwen3.8-flash 输出场景短语（不设枚举，见 merge.rs）→
/// 写 {image, scene_type}。结果文件已存在则 skip（断点续跑）；形状不合格 → 整体
/// 失败，调用方保留人工值。
fn run_scene(args: &Args) -> Result<Summary> {
    let images_dir = PathBuf::from(args.require("images-dir")?);
    let image_stem = args.require("image")?.to_string();
    let out = PathBuf::from(args.require("out")?);
    let report = PathBuf::from(args.require("report")?);
    let mut summary = Summary::default();

    if read_compatible_result(&out).is_some() {
        summary.skipped = 1;
        log("scene skip");
    } else {
        let Some(image_path) = find_image(&images_dir, &image_stem) else {
            anyhow::bail!("找不到图片：{image_stem}");
        };
        let bytes = fs::read(&image_path).map_err(|e| anyhow!("读图失败：{e}"))?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let cfg = api::ApiConfig::from_env()?;
        log_config(&cfg);
        let scene_template = args.optional("prompt-file").and_then(read_prompt_file);
        let (content, used) = api::call_vlm(&cfg, &merge::build_scene_prompt_from(scene_template.as_deref()), &b64)?;
        summary.usage = used;
        let guessed = merge::scene_type_of(&merge::extract_json_value(&content)?)?;
        write_json(&out, &serde_json::json!({ "producer": PRODUCER, "image": image_stem, "scene_type": guessed }))?;
        summary.done = 1;
        log(&format!("scene ok {guessed}"));
    }
    write_json(&report, &summary.to_value())?;
    Ok(summary)
}

// ── 汇总 ─────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Summary {
    done: usize,
    failed: Vec<(String, String)>,
    skipped: usize,
    /// 本次运行的 API token 用量合计（pack 等无 API 子命令保持 0）
    usage: api::Usage,
}

impl Summary {
    fn to_value(&self) -> serde_json::Value {
        serde_json::json!({
            "done": self.done,
            "failed": self.failed.iter().map(|(image, reason)| serde_json::json!({ "image": image, "reason": reason })).collect::<Vec<_>>(),
            "skipped": self.skipped,
            "usage": { "input_tokens": self.usage.input_tokens, "output_tokens": self.usage.output_tokens },
        })
    }
}

/// 开跑先报一行当前生效的模型（面板顶栏展示用；凭据覆盖值只有这里知道）
fn log_config(cfg: &api::ApiConfig) {
    log(&format!("config ocr_model={} vlm_model={}", cfg.ocr_model, cfg.vlm_model));
}

/// 整次运行中止时的退出码归类：读盘类 → 2，解码类 → 3，API/key 类 → 4，写盘类 → 5
fn classify_error(err: anyhow::Error) -> (u8, anyhow::Error) {
    let message = err.to_string();
    if message.contains("API key") || message.contains("HTTP") || message.contains("解析 API") {
        (EXIT_API, err)
    } else if message.contains("解码") || message.contains("尺寸") {
        (EXIT_DECODE, err)
    } else if message.contains("写") {
        (EXIT_WRITE, err)
    } else {
        (EXIT_READ, err)
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = argv.first() else {
        return fail(EXIT_USAGE, "缺少子命令；可用：ocr / review / pack");
    };
    if command == "--version" || command == "-v" {
        log(concat!("qwen-ocr ", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }
    let rest = &argv[1..];
    let result = match command.as_str() {
        "ocr" => Args::parse(rest).map_err(|e| (EXIT_USAGE, e)).and_then(|args| run_ocr(&args).map_err(classify_error)),
        "review" => Args::parse(rest).map_err(|e| (EXIT_USAGE, e)).and_then(|args| run_review(&args).map_err(classify_error)),
        "pack" => Args::parse(rest).map_err(|e| (EXIT_USAGE, e)).and_then(|args| run_pack(&args).map_err(classify_error)),
        "scene" => Args::parse(rest).map_err(|e| (EXIT_USAGE, e)).and_then(|args| run_scene(&args).map_err(classify_error)),
        other => Err((EXIT_USAGE, anyhow!("未知子命令：{other}"))),
    };
    match result {
        Ok(summary) => {
            log(&format!(
                "summary done={} failed={} skipped={} in={} out={}",
                summary.done,
                summary.failed.len(),
                summary.skipped,
                summary.usage.input_tokens,
                summary.usage.output_tokens
            ));
            ExitCode::SUCCESS
        }
        Err((code, err)) => fail(code, &err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_compatible_result_checks_producer() {
        let dir = std::env::temp_dir().join(format!("qwen-ocr-producer-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("F000001.json");

        // 文件缺失 → None
        assert!(read_compatible_result(&path).is_none());

        // 无 producer 键（0.2.4 及更早的上一代产物）→ None，需重算
        fs::write(&path, r#"{"image":"F000001","boxes":[]}"#).unwrap();
        assert!(read_compatible_result(&path).is_none());

        // producer 版本不匹配 → None
        fs::write(&path, r#"{"producer":"qwen-ocr/0.2.4","image":"F000001"}"#).unwrap();
        assert!(read_compatible_result(&path).is_none());

        // 与当前二进制一致 → 命中缓存
        fs::write(&path, format!(r#"{{"producer":"{PRODUCER}","image":"F000001"}}"#)).unwrap();
        assert!(read_compatible_result(&path).is_some());

        // 非法 JSON → None
        fs::write(&path, "not json").unwrap();
        assert!(read_compatible_result(&path).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
