//! bbox 转换、复核 prompt 组装与合并逻辑——口径移植 refs ocr_client.py / vlm_reviewer.py。

use anyhow::Result;
use serde::{Deserialize, Serialize};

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

/// 复核 prompt（refs vlm_reviewer.py 原样移植；indexed = [{idx, text, bbox}] 的 JSON）
pub fn build_review_prompt(width: i64, height: i64, boxes: &[Box]) -> String {
    let indexed: Vec<serde_json::Value> = boxes
        .iter()
        .enumerate()
        .map(|(idx, b)| {
            serde_json::json!({ "idx": idx, "text": b.text, "bbox": b.bbox })
        })
        .collect();
    format!(
        "你是中文视频OCR数据集标注质检专家。图片分辨率为{width}x{height}。\n下面是高精OCR检测到的候选文字与坐标 [x_min, y_min, x_max, y_max]：\n{}\n\n请对照原图完成以下标注，严格只输出合法JSON，不要输出额外说明：\n1. light_tag (bool): 是否存在严重反光或过曝导致文字无法辨认。\n2. mohu_tag (bool): 是否存在严重运动模糊或脱焦导致文字无法辨认。\n3. tiny_or_angle_tag (bool): 是否存在远距离过小或明显倾斜透视文字。\n4. items (list): 对每个候选idx输出 {{\"idx\": int, \"keep\": bool, \"text\": str, \"is_subtitle\": bool}}：\n   - keep: 真实文字填true，背景纹饰误检噪声填false。\n   - text: 严格核对原图文字，修正错漏字与全角中文标点，保留繁体原字。\n   - is_subtitle: 底部动态口播/解说硬字幕填true，顶部标题/栏目/展签/匾额等原生文字填false。\n输出格式：{{\"light_tag\": false, \"mohu_tag\": false, \"tiny_or_angle_tag\": false, \"items\": []}}",
        serde_json::to_string(&indexed).unwrap_or_default()
    )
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
        let prompt = build_review_prompt(720, 1280, &[box_of("河南博物院", [43, 70, 148, 92])]);
        assert!(prompt.contains("720x1280"));
        assert!(prompt.contains("河南博物院"));
        assert!(prompt.contains("输出格式"));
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
                ReviewItem { idx: 0, keep: true, text: "正字".into(), is_subtitle: Some(false) },
                ReviewItem { idx: 1, keep: false, text: String::new(), is_subtitle: Some(false) },
                // idx 2 缺项
                ReviewItem { idx: 3, keep: true, text: String::new(), is_subtitle: None },
            ],
        };
        let outcome = merge_review(boxes, &verdict, 720, 1280);
        assert_eq!(outcome.boxes.len(), 3);
        assert_eq!(outcome.boxes[0].text, "正字");
        assert_eq!(outcome.boxes[0].source, VLM_SOURCE);
        assert!(!outcome.boxes[1].is_subtitle); // 无项（VLM 缺 idx 保框）：y_min=100 < 921 → false
        assert!(outcome.boxes[2].is_subtitle); // 底部（is_subtitle=None）：几何兜底 1006 ≥ 921 → true
        assert!(outcome.light);
    }

    #[test]
    fn extract_json_from_wrapped_text() {
        let verdict = extract_json("说明文字 {\"light_tag\":true,\"items\":[{\"idx\":0,\"keep\":true}]} 尾巴").unwrap();
        assert!(verdict.light_tag);
        assert_eq!(verdict.items.len(), 1);
        assert!(extract_json("no json").is_err());
    }
}
