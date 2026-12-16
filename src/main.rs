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
mod count;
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

pub(crate) fn list_images(images_dir: &Path, only: Option<&str>) -> Result<Vec<String>> {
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

pub(crate) fn find_image(images_dir: &Path, stem: &str) -> Option<PathBuf> {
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

pub(crate) fn write_json(path: &Path, value: &serde_json::Value) -> Result<()> {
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
                let attempt = ocr_frame(&cfg, &image_path, ocr_prompt.as_deref());
                match attempt {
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

/// 切块兜底的网格：横图 3×2、竖图 2×3，相邻块重叠 25%。密排画面（整面墙的证书、
/// 满屏弹幕）整图识别时模型输出动辄上千个文字块、超出输出上限或 JSON 结构损坏；
/// 每块只有 1/6 的文字量，输出短而稳定。重叠保证被块边界切开的文字行至少在一块里是完整的。
const TILE_COLS_ROWS_LANDSCAPE: (u32, u32) = (3, 2);
const TILE_COLS_ROWS_PORTRAIT: (u32, u32) = (2, 3);
const TILE_OVERLAP: f64 = 0.25;
/// 单次复核的框数上限：每框回填约 50-60 token，40 框 ≈ 2.5k，远低于 VLM 输出上限
const REVIEW_CHUNK: usize = 40;

/// 切块网格 [(x0, y0, w, h)]：覆盖整图且不越界。图太小切不动（单块 < 64px）→ 空 vec
pub(crate) fn tile_grid(width: u32, height: u32) -> Vec<[u32; 4]> {
    let (cols, rows) = if width >= height { TILE_COLS_ROWS_LANDSCAPE } else { TILE_COLS_ROWS_PORTRAIT };
    let step_x = width / cols;
    let step_y = height / rows;
    if step_x < 64 || step_y < 64 {
        return Vec::new();
    }
    let lead_x = ((step_x as f64) * TILE_OVERLAP / 2.0).round() as u32;
    let lead_y = ((step_y as f64) * TILE_OVERLAP / 2.0).round() as u32;
    let tile_w = (step_x + 2 * lead_x).min(width);
    let tile_h = (step_y + 2 * lead_y).min(height);
    let mut tiles = Vec::with_capacity((cols * rows) as usize);
    for row in 0..rows {
        for col in 0..cols {
            let x0 = (col * step_x).saturating_sub(lead_x).min(width - tile_w);
            let y0 = (row * step_y).saturating_sub(lead_y).min(height - tile_h);
            tiles.push([x0, y0, tile_w, tile_h]);
        }
    }
    tiles
}

/// 两框的重叠度：交集面积 / 较小框面积（0..1）
fn overlap_ratio(a: [i64; 4], b: [i64; 4]) -> f64 {
    let ix = (a[2].min(b[2]) - a[0].max(b[0])).max(0);
    let iy = (a[3].min(b[3]) - a[1].max(b[1])).max(0);
    let inter = (ix * iy) as f64;
    let area = |r: [i64; 4]| ((r[2] - r[0]).max(1) * (r[3] - r[1]).max(1)) as f64;
    let smaller = area(a).min(area(b));
    if smaller <= 0.0 { 0.0 } else { inter / smaller }
}

const DROP_FIRST: usize = 0;
const DROP_SECOND: usize = 1;
const JOIN_A_FIRST: usize = 2;
const JOIN_B_FIRST: usize = 3;

/// 被块边界切断的长文字行拼回一条。切块之间有重叠，一条横跨块边界的文字行（比单块
/// 还宽的大标题、字幕）会被相邻两块各报一段，两段在重叠区里横向重叠、文字有公共部分。
/// 仅凭文字去重处理不了这种「片段对片段」的情形（互不为子串），需要按重叠串拼接。
pub(crate) fn merge_line_fragments(mut boxes: Vec<merge::Box>) -> Vec<merge::Box> {
    enum Action {
        Drop(usize),
        Join { keep: usize, remove: usize, combined: merge::Box },
    }
    // 一条长行可能被切成 3 段以上：每次合并一对，循环到不再变化
    loop {
        let mut action: Option<Action> = None;
        'search: for i in 0..boxes.len() {
            for j in (i + 1)..boxes.len() {
                let Some(rel) = fragment_relation(&boxes[i], &boxes[j]) else {
                    continue;
                };
                if rel == DROP_FIRST {
                    action = Some(Action::Drop(i));
                    break 'search;
                }
                if rel == DROP_SECOND {
                    action = Some(Action::Drop(j));
                    break 'search;
                }
                let (li, ri) = if rel == JOIN_A_FIRST { (i, j) } else { (j, i) };
                let Some(text) = join_overlap(&boxes[li].text, &boxes[ri].text) else {
                    continue;
                };
                let bbox = [
                    boxes[li].bbox[0].min(boxes[ri].bbox[0]),
                    boxes[li].bbox[1].min(boxes[ri].bbox[1]),
                    boxes[li].bbox[2].max(boxes[ri].bbox[2]),
                    boxes[li].bbox[3].max(boxes[ri].bbox[3]),
                ];
                action = Some(Action::Join {
                    keep: li,
                    remove: ri,
                    combined: merge::Box {
                        text,
                        bbox,
                        polygon: rect_polygon(bbox),
                        is_subtitle: false,
                        source: merge::OCR_SOURCE.into(),
                        confidence: None,
                    },
                });
                break 'search;
            }
        }
        match action {
            None => break,
            Some(Action::Drop(idx)) => {
                boxes.remove(idx);
            }
            Some(Action::Join { keep, remove, combined }) => {
                let (first, second) = if keep < remove { (keep, remove) } else { (remove, keep) };
                boxes.remove(second);
                boxes.remove(first);
                boxes.push(combined);
            }
        }
    }
    boxes
}

/// 两框沿文字行方向的判定。返回 None = 不是切片段关系；Some(DropFirst) / Some(DropSecond)
/// = 其中一个是落在另一个里的残字，该丢弃；Some(JoinAFirst) / Some(JoinBFirst) = 应拼接。
fn fragment_relation(a: &merge::Box, b: &merge::Box) -> Option<usize> {
    let tall = |r: &merge::Box| (r.bbox[3] - r.bbox[1]) > (r.bbox[2] - r.bbox[0]);
    let vertical_text = tall(a) && tall(b);
    // along = 沿文字方向（横排看 x，竖排看 y）；across = 垂直方向
    let (a_along, b_along) = if vertical_text { (a.bbox[3] - a.bbox[1], b.bbox[3] - b.bbox[1]) } else { (a.bbox[2] - a.bbox[0], b.bbox[2] - b.bbox[0]) };
    let (a_across, b_across) = if vertical_text { (a.bbox[2] - a.bbox[0], b.bbox[2] - b.bbox[0]) } else { (a.bbox[3] - a.bbox[1], b.bbox[3] - b.bbox[1]) };
    let along_ov = if vertical_text { a.bbox[3].min(b.bbox[3]) - a.bbox[1].max(b.bbox[1]) } else { a.bbox[2].min(b.bbox[2]) - a.bbox[0].max(b.bbox[0]) };
    let across_ov = if vertical_text { a.bbox[2].min(b.bbox[2]) - a.bbox[0].max(b.bbox[0]) } else { a.bbox[3].min(b.bbox[3]) - a.bbox[1].max(b.bbox[1]) };
    let a_in_b = overlap_ratio(a.bbox, b.bbox) >= 0.85;
    let b_in_a = overlap_ratio(b.bbox, b.bbox) >= 0.85;
    if along_ov <= 0 {
        return None;
    }
    if !a_in_b && !b_in_a {
        // 非包含关系：要求沿文字方向有实质重叠（≥ 较短框的 10%），且垂直方向基本同行
        //（纵向重叠 ≥ 较矮框的 60%）——同一行里并排的独立文字块不满足，不会被误拼
        if along_ov * 10 < a_along.min(b_along) || across_ov.max(0) * 5 < a_across.min(b_across) * 3 {
            return None;
        }
    }
    if a_in_b && a.text.chars().count() <= 2 {
        return Some(DROP_FIRST);
    }
    if b_in_a && b.text.chars().count() <= 2 {
        return Some(DROP_SECOND);
    }
    let a_first = if vertical_text { a.bbox[1] <= b.bbox[1] } else { a.bbox[0] <= b.bbox[0] };
    Some(if a_first { JOIN_A_FIRST } else { JOIN_B_FIRST })
}

/// A 的后缀与 B 的前缀的最长公共串（≥ 2 字）拼接；找不到返回 None
pub(crate) fn join_overlap(a: &str, b: &str) -> Option<String> {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    for k in (2..=a.len().min(b.len())).rev() {
        if a[a.len() - k..] == b[..k] {
            return Some(a.iter().chain(&b[k..]).collect());
        }
    }
    None
}

fn rect_polygon(b: [i64; 4]) -> Vec<i64> {
    vec![b[0], b[1], b[2], b[1], b[2], b[3], b[0], b[3]]
}

fn compact_text(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 多块结果合并去重：重叠度 ≥ 0.5 且文字相同/互为子串（同一条文字行被相邻块各识别一次，
/// 或块边界切出的残片与完整行）→ 保留字数多的那条
pub(crate) fn dedup_boxes(mut boxes: Vec<merge::Box>) -> Vec<merge::Box> {
    let mut dropped = vec![false; boxes.len()];
    for i in 0..boxes.len() {
        if dropped[i] {
            continue;
        }
        for j in (i + 1)..boxes.len() {
            if dropped[j] {
                continue;
            }
            if overlap_ratio(boxes[i].bbox, boxes[j].bbox) < 0.5 {
                continue;
            }
            let (a, b) = (compact_text(&boxes[i].text), compact_text(&boxes[j].text));
            let same_line = a == b || a.contains(&b) || b.contains(&a);
            if !same_line {
                continue;
            }
            // 字数少的让位；一样长丢后者
            if boxes[j].text.chars().count() >= boxes[i].text.chars().count() {
                dropped[i] = true;
                break;
            }
            dropped[j] = true;
        }
    }
    boxes.retain(|_| true);
    let keep = dropped;
    boxes.into_iter().zip(keep).filter(|(_, d)| !d).map(|(b, _)| b).collect()
}

/// 阅读序：自上而下分行（纵向重叠 ≥ 50% 视为同一行），行内自左向右
pub(crate) fn sort_reading_order(boxes: &mut [merge::Box]) {
    boxes.sort_by_key(|b| (b.bbox[1], b.bbox[0]));
    let mut row_start = 0usize;
    let mut row_bottom = 0i64;
    for i in 0..boxes.len() {
        let (top, bottom) = (boxes[i].bbox[1], boxes[i].bbox[3]);
        if i == row_start {
            row_bottom = bottom;
            continue;
        }
        // 与当前行的纵向重叠不足自身高度的一半 → 另起一行
        let overlap = (bottom.min(row_bottom) - top).max(0);
        if overlap * 2 < bottom - top {
            boxes[row_start..i].sort_by_key(|b| b.bbox[0]);
            row_start = i;
            row_bottom = bottom;
        } else {
            row_bottom = row_bottom.max(bottom);
        }
    }
    let end = boxes.len();
    boxes[row_start..end].sort_by_key(|b| b.bbox[0]);
}

fn words_to_boxes(words: Vec<api::OcrWord>, width: i64, height: i64) -> Vec<merge::Box> {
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
    boxes
}

/// 一次图片 OCR：读盘 → base64 → API → 8 点转 bbox。
/// Err 只可能是 Unstructured（输出结构化失败）——其余错误已归一为 Fatal 由调用方直接落失败
fn ocr_one(cfg: &api::ApiConfig, image_path: &Path, text_prompt: Option<&str>) -> Result<(Vec<merge::Box>, api::Usage), api::OcrFailure> {
    let bytes = fs::read(image_path).map_err(|e| api::OcrFailure::Fatal(anyhow!("读图失败：{e}")))?;
    let (width, height) = image_size(image_path).map_err(api::OcrFailure::Fatal)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let (words, usage) = api::call_ocr(cfg, &b64, text_prompt)?;
    Ok((words_to_boxes(words, width, height), usage))
}

/// 单帧完整流程：整图 OCR → 输出结构化失败则切块兜底。
/// 密排画面（整面墙的证书、满屏弹幕）整图识别时模型输出动辄上千个文字块，超出输出上限
/// 或 JSON 结构损坏。绝不把「模型有输出但 0 文字块」当成空结果落盘——那会被断点续跑
/// 永久 skip，表现为「这帧没有标注」
fn ocr_frame(cfg: &api::ApiConfig, image_path: &Path, text_prompt: Option<&str>) -> Result<(Vec<merge::Box>, api::Usage)> {
    match ocr_one(cfg, image_path, text_prompt) {
        Ok(ok) => Ok(ok),
        Err(api::OcrFailure::Fatal(err)) => Err(err),
        Err(failure @ api::OcrFailure::Unstructured { .. }) => {
            // 进度行之外的说明行（调用方忽略未知行）：哪一帧走了切块兜底、原因是什么
            log(&format!("{} {failure}", image_path.file_stem().and_then(|s| s.to_str()).unwrap_or("?")));
            let (width, height) = image_size(image_path)?;
            ocr_one_tiled(cfg, image_path, text_prompt, width, height, failure.usage())
        }
    }
}

/// 切块识别（整图结构化失败后的兜底）：逐块送 OCR，坐标平移回整图，合并去重。
/// 至少一块结构化成功才算成功（各块都 legitimately 返回空 → 整帧确实没字）；
/// 全部块都结构化失败、或出现传输类错误 → Err
fn ocr_one_tiled(
    cfg: &api::ApiConfig,
    image_path: &Path,
    text_prompt: Option<&str>,
    width: i64,
    height: i64,
    mut usage: api::Usage,
) -> Result<(Vec<merge::Box>, api::Usage)> {
    let tiles = tile_grid(width as u32, height as u32);
    if tiles.is_empty() {
        anyhow::bail!("图片太小（{width}x{height}），无法切块识别");
    }
    let img = image::ImageReader::open(image_path)
        .map_err(|e| anyhow!("打开图片失败：{e}"))?
        .decode()
        .map_err(|e| anyhow!("解码图片失败：{e}"))?;
    let mut collected = Vec::new();
    let mut structured = 0usize;
    let mut last_reason = String::from("无切块");
    for [x0, y0, tw, th] in tiles {
        let tile = img.crop_imm(x0, y0, tw, th);
        let mut jpeg = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
        tile.write_with_encoder(encoder).map_err(|e| anyhow!("编码切块 JPEG 失败：{e}"))?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        match api::call_ocr(cfg, &b64, text_prompt) {
            Ok((words, used)) => {
                usage += used;
                structured += 1;
                for mut word in words {
                    for i in (0..word.location.len()).step_by(2) {
                        word.location[i] += x0 as f64;
                        if i + 1 < word.location.len() {
                            word.location[i + 1] += y0 as f64;
                        }
                    }
                    collected.push(word);
                }
            }
            Err(api::OcrFailure::Fatal(err)) => return Err(err),
            Err(api::OcrFailure::Unstructured { finish, output_chars, usage: used }) => {
                usage += used;
                last_reason = format!("finish_reason={finish}，原始输出 {output_chars} 字符");
            }
        }
    }
    if structured == 0 {
        anyhow::bail!("切块识别仍无法结构化（{last_reason}）");
    }
    let mut boxes = words_to_boxes(collected, width, height);
    boxes = merge_line_fragments(boxes);
    boxes = dedup_boxes(boxes);
    sort_reading_order(&mut boxes);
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
    let mut usage = api::Usage::default();
    if boxes.len() <= REVIEW_CHUNK {
        let prompt = merge::build_review_prompt_from(template, width, height, &boxes);
        let (content, used) = api::call_vlm(cfg, &prompt, &b64)?;
        usage += used;
        let verdict = merge::extract_json(&content)?;
        return Ok((merge::merge_review(boxes, &verdict, width, height), usage));
    }
    // 框多的画面分批复核：每批 ≤ REVIEW_CHUNK 框，输出的 idx 平移回全局序号。
    // 三个画面级标签（反光/模糊/细小）描述的是整帧，取第一批的判断
    let mut items: Vec<merge::ReviewItem> = Vec::new();
    let mut frame_tags = None;
    for (batch, chunk) in boxes.chunks(REVIEW_CHUNK).enumerate() {
        let prompt = merge::build_review_prompt_from(template, width, height, chunk);
        let (content, used) = api::call_vlm(cfg, &prompt, &b64)?;
        usage += used;
        let verdict = merge::extract_json(&content)?;
        if batch == 0 {
            frame_tags = Some((verdict.light_tag, verdict.mohu_tag, verdict.tiny_or_angle_tag));
        }
        items.extend(rebase_items(verdict.items, batch * REVIEW_CHUNK));
    }
    let (light_tag, mohu_tag, tiny_or_angle_tag) = frame_tags.unwrap_or((false, false, false));
    let verdict = merge::ReviewVerdict { light_tag, mohu_tag, tiny_or_angle_tag, items };
    Ok((merge::merge_review(boxes, &verdict, width, height), usage))
}

/// 分批复核的 idx 平移：批内序号 → 全局序号
pub(crate) fn rebase_items(mut items: Vec<merge::ReviewItem>, offset: usize) -> Vec<merge::ReviewItem> {
    for item in &mut items {
        item.idx += offset;
    }
    items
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
pub(crate) struct Summary {
    pub(crate) done: usize,
    pub(crate) failed: Vec<(String, String)>,
    pub(crate) skipped: usize,
    /// 本次运行的 API token 用量合计（pack 等无 API 子命令保持 0）
    usage: api::Usage,
}

impl Summary {
    pub(crate) fn to_value(&self) -> serde_json::Value {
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
    if message.contains("API key") || message.contains("HTTP") || message.contains("解析 API") || message.contains("凭证") {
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
        return fail(EXIT_USAGE, "缺少子命令；可用：ocr / review / pack / scene / count");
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
        "count" => Args::parse(rest).map_err(|e| (EXIT_USAGE, e)).and_then(|args| count::run_count(&args).map_err(classify_error)),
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
mod tiled_tests {
    use super::*;

    fn box_of(text: &str, bbox: [i64; 4]) -> merge::Box {
        merge::Box {
            text: text.into(),
            bbox,
            polygon: vec![],
            is_subtitle: false,
            source: merge::OCR_SOURCE.into(),
            confidence: None,
        }
    }

    #[test]
    fn tile_grid_covers_image_without_overflow() {
        for (w, h) in [(3840u32, 2160u32), (2160, 3840), (1280, 720), (1001, 733)] {
            let tiles = tile_grid(w, h);
            assert_eq!(tiles.len(), 6, "{w}x{h} 应切 6 块");
            for &[x0, y0, tw, th] in &tiles {
                assert!(x0 + tw <= w && y0 + th <= h, "块越界 {w}x{h}: {x0},{y0},{tw},{th}");
            }
            // 覆盖四角
            assert!(tiles.iter().any(|&[x, y, ..]| x == 0 && y == 0));
            assert!(tiles.iter().any(|&[x, y, tw, th]| x + tw == w && y + th == h));
            // 相邻块有重叠（横/纵各取一）
            let a = tiles[0];
            let b = tiles[1];
            assert!(b[0] < a[0] + a[2], "横向相邻块应重叠");
        }
        // 太小切不动
        assert!(tile_grid(200, 120).is_empty());
    }

    #[test]
    fn dedup_keeps_full_line_over_fragment_and_across_tiles() {
        let full = "湖北省社会科学普及教育基地";
        let boxes = vec![
            box_of(full, [300, 100, 900, 160]),
            box_of(full, [302, 101, 898, 159]),        // 相邻块重复识别
            box_of("普及教育基地", [600, 102, 898, 158]), // 块边界切出的残片
            box_of("另一行文字", [300, 200, 600, 240]),   // 不重叠：保留
            box_of(full, [300, 400, 900, 460]),          // 同文字但不同位置：保留
        ];
        let kept: Vec<String> = dedup_boxes(boxes).into_iter().map(|b| b.text).collect();
        assert_eq!(kept, vec![full.to_string(), "另一行文字".to_string(), full.to_string()]);
    }

    #[test]
    fn fragments_of_one_long_line_are_joined() {
        // 一条横跨块边界的字幕：相邻两块各报一段（重叠区文字相同），外加一个被切坏的残字
        let boxes = vec![
            box_of("被确立为多个国家", [936, 1960, 1578, 2047]),
            box_of("立为多个国家级省级市级教育基地和文化交流", [1120, 1963, 2718, 2050]),
            box_of("数", [1387, 2003, 1421, 2032]),
            box_of("地和文化交流基地", [2254, 1962, 2896, 2046]),
            // 同一行但不重叠的两个独立文字块：不合并
            box_of("甲", [100, 100, 200, 140]),
            box_of("乙", [600, 102, 700, 142]),
        ];
        let merged = merge_line_fragments(boxes);
        let texts: Vec<&str> = merged.iter().map(|b| b.text.as_str()).collect();
        assert!(texts.contains(&"被确立为多个国家级省级市级教育基地和文化交流基地"), "拼接结果: {texts:?}");
        assert!(!texts.contains(&"数"), "残字应丢弃");
        assert!(texts.contains(&"甲") && texts.contains(&"乙"), "不重叠的独立框保持原样");
        let full = merged.iter().find(|b| b.text.starts_with("被确立")).unwrap();
        assert_eq!(full.bbox, [936, 1960, 2896, 2050], "框取并集");
    }

    #[test]
    fn overlapping_same_line_boxes_without_common_text_stay_apart() {
        // 横向重叠但文字没有公共部分：不拼（避免把两段不同文字粘在一起）
        let boxes = vec![box_of("完全不同的文字", [100, 100, 400, 140]), box_of("另一段内容", [380, 101, 700, 141])];
        assert_eq!(merge_line_fragments(boxes).len(), 2);
        assert_eq!(join_overlap("国家一级博物馆", "一级博物馆证书"), Some("国家一级博物馆证书".into()));
        assert_eq!(join_overlap("甲乙", "丙丁"), None);
    }

    #[test]
    fn reading_order_rows_then_left_to_right() {
        let mut boxes = vec![
            box_of("右", [900, 100, 1000, 140]),
            box_of("下行", [100, 300, 400, 340]),
            box_of("左", [100, 104, 300, 150]), // 与「右」同行（顶端差几像素）
            box_of("上行", [500, 10, 700, 60]),
        ];
        sort_reading_order(&mut boxes);
        let order: Vec<&str> = boxes.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(order, vec!["上行", "左", "右", "下行"]);
    }

    #[test]
    fn rebased_items_point_at_global_index() {
        let mut item = rebase_items(
            vec![merge::ReviewItem { idx: 3, keep: true, text: String::new(), is_subtitle: None, confidence: None }],
            40,
        );
        assert_eq!(item[0].idx, 43);
        item[0].idx = 0;
        assert_eq!(rebase_items(item, 0)[0].idx, 0);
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
