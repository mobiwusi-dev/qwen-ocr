//! bbox 转换、复核 prompt 组装与合并逻辑——口径移植 refs ocr_client.py / vlm_reviewer.py。

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::Write as _;

pub const OCR_SOURCE: &str = "ocr";
pub const VLM_SOURCE: &str = "vlm";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Box {
    pub text: String,
    /// [x_min, y_min, x_max, y_max]
    pub bbox: [i64; 4],
    /// 8 点多边形
    #[serde(default)]
    pub polygon: Vec<i64>,
    pub is_subtitle: bool,
    #[serde(default = "default_source")]
    pub source: String,
    /// review 阶段 VLM 打的文本置信度 0-100；ocr 原始阶段无分（None，不序列化）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u32>,
}

fn default_source() -> String {
    OCR_SOURCE.to_string()
}

/// 8 点 → [x_min,y_min,x_max,y_max]：min 钳 0、max 钳画布（≤0 不封顶）；退化框返回 None
pub fn polygon_to_bbox(polygon: &[f64], width: i64, height: i64) -> Option<[i64; 4]> {
    if polygon.len() < 8 {
        return None;
    }
    let xs: Vec<i64> = polygon.iter().step_by(2).map(|v| v.round() as i64).collect();
    let ys: Vec<i64> = polygon.iter().skip(1).step_by(2).map(|v| v.round() as i64).collect();
    let raw_x_max = *xs.iter().max()?;
    let raw_y_max = *ys.iter().max()?;
    let x_min = xs.iter().min().copied().unwrap_or(0).max(0);
    let y_min = ys.iter().min().copied().unwrap_or(0).max(0);
    let x_max = if width > 0 { raw_x_max.min(width) } else { raw_x_max };
    let y_max = if height > 0 { raw_y_max.min(height) } else { raw_y_max };
    if x_max <= x_min || y_max <= y_min {
        return None;
    }
    Some([x_min, y_min, x_max, y_max])
}

/// 复核 prompt 模板（refs vlm_reviewer.py 原样移植）。占位符：{width} {height} {items}
/// （items = [{idx, text, bbox}] 的 JSON）。--prompt-file 覆盖时替换整个模板；
/// 覆盖模板缺 {items} → 视为坏模板，回落本默认（候选框发不出去是硬伤）。
pub const DEFAULT_REVIEW_PROMPT: &str = "你是中文视频OCR数据集标注质检专家。图片分辨率为{width}x{height}。\n下面是高精OCR检测到的候选文字与坐标 [x_min, y_min, x_max, y_max]：\n{items}\n\n请对照原图完成以下标注，严格只输出合法JSON，不要输出额外说明：\n1. light_tag (bool): 是否存在严重反光或过曝导致文字无法辨认。\n2. mohu_tag (bool): 是否存在严重运动模糊或脱焦导致文字无法辨认。\n3. tiny_or_angle_tag (bool): 是否存在远距离过小或明显倾斜透视文字。\n4. items (list): 对每个候选idx输出 {{\"idx\": int, \"keep\": bool, \"text\": str, \"is_subtitle\": bool, \"confidence\": int}}：\n   - keep: 真实文字填true，背景纹饰误检噪声填false，身份证/车牌/门牌等敏感信息填false（数据集不收录个人信息）。\n   - text: 严格核对原图文字，修正错漏字与全角中文标点，保留繁体原字。\n   - is_subtitle: 底部动态口播/解说硬字幕填true，顶部标题/栏目/展签/匾额等原生文字填false。\n   - confidence: 你对修正后text与原图完全一致的把握，0-100整数（100=逐字确认，60以下=辨认存疑）。\n输出格式：{{\"light_tag\": false, \"mohu_tag\": false, \"tiny_or_angle_tag\": false, \"items\": []}}";

/// 组装复核 prompt：template=None 用内置默认
pub fn build_review_prompt_from(template: Option<&str>, width: i64, height: i64, boxes: &[Box]) -> String {
    let template = match template {
        Some(t) if t.contains("{items}") => t,
        Some(_) => {
            let _ = writeln!(std::io::stderr(), "qwen-ocr: 覆盖模板缺 {{items}} 占位符，回落内置默认");
            DEFAULT_REVIEW_PROMPT
        }
        None => DEFAULT_REVIEW_PROMPT,
    };
    let indexed: Vec<serde_json::Value> = boxes
        .iter()
        .enumerate()
        .map(|(idx, b)| {
            serde_json::json!({ "idx": idx, "text": b.text, "bbox": b.bbox })
        })
        .collect();
    template
        .replace("{width}", &width.to_string())
        .replace("{height}", &height.to_string())
        .replace("{items}", &serde_json::to_string(&indexed).unwrap_or_default())
}

#[derive(Debug, Deserialize)]
pub struct ReviewVerdict {
    #[serde(default)]
    pub light_tag: bool,
    #[serde(default)]
    pub mohu_tag: bool,
    #[serde(default)]
    pub tiny_or_angle_tag: bool,
    #[serde(default)]
    pub items: Vec<ReviewItem>,
}

#[derive(Debug, Deserialize)]
pub struct ReviewItem {
    pub idx: usize,
    #[serde(default = "default_true")]
    pub keep: bool,
    #[serde(default)]
    pub text: String,
    /// None = 模型没给 → 几何兜底
    #[serde(default)]
    pub is_subtitle: Option<bool>,
    /// VLM 打的文本置信度 0-100（越界钳制；缺省 None 不写入）
    #[serde(default)]
    pub confidence: Option<i64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct ReviewOutcome {
    pub boxes: Vec<Box>,
    pub light: bool,
    pub mohu: bool,
    pub tiny_or_angle: bool,
}

/// 从模型输出文本抽 JSON（\\{[\\s\\S]*\\}）
pub fn extract_json(content: &str) -> Result<ReviewVerdict> {
    Ok(serde_json::from_value(extract_json_value(content)?)?)
}

/// 同上，但返回原始 Value（scene 分类等非 ReviewVerdict 形状复用）
pub fn extract_json_value(content: &str) -> Result<serde_json::Value> {
    let start = content.find('{');
    let end = content.rfind('}');
    let (Some(start), Some(end)) = (start, end) else {
        anyhow::bail!("模型输出里找不到 JSON");
    };
    if end <= start {
        anyhow::bail!("模型输出里找不到 JSON");
    }
    Ok(serde_json::from_str(&content[start..=end])?)
}

// ── scene 分类（单帧 → scene_type 短语）──────────────────────────────────────

/// scene 分类 prompt 模板（无占位符）：不设枚举（采集口径是开放集合：文旅/古建/非遗/地方小吃…），
/// 用示例引导输出短标签，人工可在面板里改。--prompt-file 覆盖整个模板。
pub const DEFAULT_SCENE_PROMPT: &str = "这是一条视频的截帧。请用一个简短的场景类型短语概括画面内容，例如：文物展示、美食制作、非遗手工艺、古建筑、自然风光、历史讲解、户外实拍等，也可以是其他更贴切的短语（不超过 10 个字）。\n只输出 JSON，格式为 {\"scene_type\": \"<短语>\"}，不要输出任何其他内容。";

pub fn build_scene_prompt_from(template: Option<&str>) -> String {
    template.filter(|t| !t.trim().is_empty()).unwrap_or(DEFAULT_SCENE_PROMPT).to_string()
}

/// 模型输出 → scene_type：只校验形状（非空、≤20 字、单行），不限制词表；
/// 不合格报错，由调用方保留人工值；长度上限 10 字。
pub fn scene_type_of(value: &serde_json::Value) -> Result<String> {
    let guessed = value["scene_type"].as_str().unwrap_or("").trim().to_string();
    if guessed.is_empty() || guessed.chars().count() > 10 || guessed.contains(['\n', '\r', '"']) {
        anyhow::bail!("场景分类结果不合形状：\"{guessed}\"");
    }
    Ok(guessed)
}

/// 合并：VLM 缺 idx → 保框；keep=false → 弃框；text 空 → 回退原 text；
/// is_subtitle 几何兜底 y_min ≥ int(height*0.72)（height≤0 回落 900）
pub fn merge_review(boxes: Vec<Box>, verdict: &ReviewVerdict, width: i64, height: i64) -> ReviewOutcome {
    let threshold = if height > 0 { (height as f64 * 0.72) as i64 } else { 900 };
    let _ = width;
    let mut merged: Vec<Box> = Vec::new();
    for (idx, mut b) in boxes.into_iter().enumerate() {
        let Some(item) = verdict.items.iter().find(|i| i.idx == idx) else {
            // VLM 没给这个 idx：保框，几何兜底
            b.is_subtitle = b.bbox[1] >= threshold;
            merged.push(b);
            continue;
        };
        if !item.keep {
            continue;
        }
        if !item.text.trim().is_empty() {
            b.source = if item.text != b.text { VLM_SOURCE.into() } else { OCR_SOURCE.into() };
            b.text = item.text.clone();
        }
        b.confidence = item.confidence.map(|c| c.clamp(0, 100) as u32);
        b.is_subtitle = item.is_subtitle.unwrap_or(b.bbox[1] >= threshold);
        merged.push(b);
    }
    ReviewOutcome {
        boxes: merged,
        light: verdict.light_tag,
        mohu: verdict.mohu_tag,
        tiny_or_angle: verdict.tiny_or_angle_tag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_of(text: &str, bbox: [i64; 4]) -> Box {
        Box {
            text: text.into(),
            bbox,
            polygon: vec![],
            is_subtitle: false,
            source: OCR_SOURCE.into(),
            confidence: None,
        }
    }

    #[test]
    fn bbox_clamps() {
        assert_eq!(polygon_to_bbox(&[10.4, 20.5, 110.6, 20.5, 110.6, 60.1, 10.4, 60.1], 720, 1280), Some([10, 21, 111, 60]));
        assert_eq!(polygon_to_bbox(&[-5.0, -3.0, 100.0, -3.0, 100.0, 50.0, -5.0, 50.0], 720, 1280), Some([0, 0, 100, 50]));
        assert_eq!(polygon_to_bbox(&[700.0, 20.0, 800.0, 20.0, 800.0, 60.0, 700.0, 60.0], 720, 1280), Some([700, 20, 720, 60]));
        // width≤0 不封顶
        assert_eq!(polygon_to_bbox(&[10.0, 20.0, 110.0, 20.0, 110.0, 60.0, 10.0, 60.0], 0, 0), Some([10, 20, 110, 60]));
        // 退化
        assert_eq!(polygon_to_bbox(&[5.0; 8], 720, 1280), None);
        assert_eq!(polygon_to_bbox(&[], 720, 1280), None);
    }

    #[test]
    fn prompt_contains_dims_and_indexed() {
        let prompt = build_review_prompt_from(None, 720, 1280, &[box_of("河南博物院", [43, 70, 148, 92])]);
        assert!(prompt.contains("720x1280"));
        assert!(prompt.contains("河南博物院"));
        assert!(prompt.contains("输出格式"));
    }

    #[test]
    fn scene_helpers() {
        // prompt：示例引导 + JSON 输出约定，不设枚举
        let prompt = build_scene_prompt_from(None);
        assert!(prompt.contains("文物展示"));
        assert!(prompt.contains("\"scene_type\""));
        assert!(!prompt.contains("只能从以下候选"));
        // 形状校验：合法短语通过；空/超长/换行报错（词表不限）
        let value = serde_json::json!({ "scene_type": "非遗手工艺" });
        assert_eq!(scene_type_of(&value).unwrap(), "非遗手工艺");
        assert!(scene_type_of(&serde_json::json!({ "scene_type": "  " })).is_err());
        assert!(scene_type_of(&serde_json::json!({ "scene_type": "一个特别特别特别特别长的场景描述" })).is_err());
        assert!(scene_type_of(&serde_json::json!({ "scene_type": "a\nb" })).is_err());
        assert!(scene_type_of(&serde_json::json!({})).is_err());
        // 模型输出抽原始 JSON（非 ReviewVerdict 形状）
        let raw = extract_json_value("前置说明 {\"scene_type\": \"自然风光\"} 结尾").unwrap();
        assert_eq!(raw["scene_type"].as_str().unwrap(), "自然风光");
    }

    #[test]
    fn merge_drops_keeps_and_falls_back() {
        let boxes = vec![
            box_of("错字", [0, 0, 100, 40]),
            box_of("噪声", [0, 50, 100, 90]),
            box_of("无项", [0, 100, 100, 140]),
            box_of("底部", [10, 1006, 200, 1045]),
        ];
        let verdict = ReviewVerdict {
            light_tag: true,
            mohu_tag: false,
            tiny_or_angle_tag: false,
            items: vec![
                ReviewItem { idx: 0, keep: true, text: "正字".into(), is_subtitle: Some(false), confidence: Some(88) },
                ReviewItem { idx: 1, keep: false, text: String::new(), is_subtitle: Some(false), confidence: Some(10) },
                // idx 2 缺项
                ReviewItem { idx: 3, keep: true, text: String::new(), is_subtitle: None, confidence: None },
            ],
        };
        let outcome = merge_review(boxes, &verdict, 720, 1280);
        assert_eq!(outcome.boxes.len(), 3);
        assert_eq!(outcome.boxes[0].text, "正字");
        assert_eq!(outcome.boxes[0].source, VLM_SOURCE);
        assert_eq!(outcome.boxes[0].confidence, Some(88)); // VLM 打分透传
        assert!(!outcome.boxes[1].is_subtitle); // 无项（VLM 缺 idx 保框）：y_min=100 < 921 → false
        assert_eq!(outcome.boxes[1].confidence, None); // 缺 idx 保框不给虚构分
        assert!(outcome.boxes[2].is_subtitle); // 底部（is_subtitle=None）：几何兜底 1006 ≥ 921 → true
        assert_eq!(outcome.boxes[2].confidence, None); // confidence=None 不覆盖
        assert!(outcome.light);
    }

    #[test]
    fn merge_clamps_confidence() {
        let verdict = ReviewVerdict {
            light_tag: false,
            mohu_tag: false,
            tiny_or_angle_tag: false,
            items: vec![
                ReviewItem { idx: 0, keep: true, text: "高分".into(), is_subtitle: None, confidence: Some(250) },
                ReviewItem { idx: 1, keep: true, text: "低分".into(), is_subtitle: None, confidence: Some(-30) },
            ],
        };
        let outcome = merge_review(vec![box_of("高分", [0, 0, 10, 10]), box_of("低分", [0, 20, 10, 30])], &verdict, 720, 1280);
        assert_eq!(outcome.boxes[0].confidence, Some(100)); // 超 100 钳到 100
        assert_eq!(outcome.boxes[1].confidence, Some(0)); // 负数钳到 0
    }

    #[test]
    fn confidence_not_serialized_when_none() {
        // ocr 原始阶段 None 不出键（旧消费方 schema 不变）
        let value = serde_json::to_value(box_of("无分", [0, 0, 10, 10])).unwrap();
        assert!(value.get("confidence").is_none());
        let with_score = serde_json::json!({ "text": "x", "bbox": [0,0,1,1], "is_subtitle": false, "source": "vlm", "confidence": 77 });
        let parsed: Box = serde_json::from_value(with_score).unwrap();
        assert_eq!(parsed.confidence, Some(77));
    }

    #[test]
    fn review_prompt_template_override() {
        // 默认模板：占位符全插值 + confidence 指令在
        let prompt = build_review_prompt_from(None, 720, 1280, &[box_of("河南博物院", [43, 70, 148, 92])]);
        assert!(prompt.contains("720x1280"));
        assert!(prompt.contains("河南博物院"));
        assert!(prompt.contains("confidence"));
        // 覆盖模板：{items} 在 → 用覆盖内容，{width}/{height} 缺席不炸
        let custom = build_review_prompt_from(Some("自定义 {items} 结束"), 720, 1280, &[box_of("甲", [0, 0, 1, 1])]);
        assert!(custom.starts_with("自定义 [{"));
        assert!(custom.ends_with("结束"));
        // 覆盖模板缺 {items} → 回落内置默认（候选框发不出去是硬伤）
        let bad = build_review_prompt_from(Some("没有占位符"), 720, 1280, &[box_of("甲", [0, 0, 1, 1])]);
        assert!(bad.contains("720x1280"));
        assert!(bad.contains("候选文字"));
    }

    #[test]
    fn scene_prompt_template_override() {
        assert!(build_scene_prompt_from(None).contains("文物展示"));
        let custom = build_scene_prompt_from(Some("自定义场景指令"));
        assert_eq!(custom, "自定义场景指令");
        // 空白覆盖回落默认
        assert_eq!(build_scene_prompt_from(Some("   ")), DEFAULT_SCENE_PROMPT);
    }

    #[test]
    fn extract_json_from_wrapped_text() {
        let verdict = extract_json("说明文字 {\"light_tag\":true,\"items\":[{\"idx\":0,\"keep\":true}]} 尾巴").unwrap();
        assert!(verdict.light_tag);
        assert_eq!(verdict.items.len(), 1);
        assert!(extract_json("no json").is_err());
    }
}
