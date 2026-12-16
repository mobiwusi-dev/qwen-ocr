//! 百炼 API 客户端：OCR 走 DashScope 原生 multimodal-generation（非 OpenAI 兼容），
//! VLM 走同主机 OpenAI 兼容 /chat/completions。请求/响应/重试口径移植 refs。
//!
//! 配置（环境变量，宿主注入；dev 下继承本地 shell）：
//!   QWEN_OCR_API_KEY（fallback DASHSCOPE_API_KEY / BAILIAN_API_KEY）
//!   QWEN_OCR_BASE_URL（默认 refs 同款 MaaS compatible-mode/v1）
//!   QWEN_OCR_MODEL（默认 qwen-vl-ocr）/ QWEN_VLM_MODEL（默认 qwen3.8-flash）

use anyhow::{anyhow, Context, Result};
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "https://llm-1sqazeedbwiy8kgb.cn-beijing.maas.aliyuncs.com/compatible-mode/v1";
pub const DEFAULT_OCR_MODEL: &str = "qwen-vl-ocr";
pub const DEFAULT_VLM_MODEL: &str = "qwen3.8-flash";

const RETRY_ATTEMPTS: u32 = 4;
const RETRYABLE_STATUS: [u16; 5] = [429, 500, 502, 503, 504];

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub api_key: String,
    pub base_url: String,
    pub ocr_model: String,
    pub vlm_model: String,
}

impl ApiConfig {
    pub fn from_env() -> Result<Self> {
        let api_key = env_first(&["QWEN_OCR_API_KEY", "DASHSCOPE_API_KEY", "BAILIAN_API_KEY"])
            .ok_or_else(|| anyhow!("缺少 API key 环境变量（QWEN_OCR_API_KEY / DASHSCOPE_API_KEY / BAILIAN_API_KEY）"))?;
        Ok(ApiConfig {
            api_key,
            // env_first 滤空串：凭据留空时宿主可能注入空值，不能覆盖默认
            base_url: env_first(&["QWEN_OCR_BASE_URL"]).unwrap_or_else(|| DEFAULT_BASE_URL.into()),
            ocr_model: env_first(&["QWEN_OCR_MODEL"]).unwrap_or_else(|| DEFAULT_OCR_MODEL.into()),
            vlm_model: env_first(&["QWEN_VLM_MODEL"]).unwrap_or_else(|| DEFAULT_VLM_MODEL.into()),
        })
    }

    /// OCR 端点：同主机（保留 scheme+netloc）拼 DashScope 原生路径
    pub fn ocr_url(&self) -> String {
        let trimmed = self.base_url.trim_end_matches('/');
        if let Some(idx) = trimmed.find("://") {
            if let Some(slash) = trimmed[idx + 3..].find('/') {
                let (netloc, _) = trimmed.split_at(idx + 3 + slash);
                return format!("{netloc}/api/v1/services/aigc/multimodal-generation/generation");
            }
        }
        format!("{trimmed}/api/v1/services/aigc/multimodal-generation/generation")
    }

    pub fn vlm_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// 退避序列：2^attempt（1/2/4 秒）
pub fn backoff_delay(attempt: u32) -> Duration {
    Duration::from_secs(2u64.pow(attempt))
}

fn client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .context("构建 HTTP 客户端失败")
}

/// 4 次尝试：可重试状态码 / 连接超时；返回最后一次错误文本
fn request_with_retry(url: &str, api_key: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let client = client()?;
    let mut last_error = String::from("未尝试");
    for attempt in 0..RETRY_ATTEMPTS {
        let response = client
            .post(url)
            .bearer_auth(api_key)
            .json(body)
            .header("allow_redirects", "false")
            .send();
        match response {
            Ok(resp) => {
                let status = resp.status();
                if RETRYABLE_STATUS.contains(&status.as_u16()) {
                    last_error = format!("HTTP {status}");
                    if attempt + 1 < RETRY_ATTEMPTS {
                        std::thread::sleep(backoff_delay(attempt));
                        continue;
                    }
                    return Err(anyhow!("API 重试后仍失败：HTTP {status}"));
                }
                if !status.is_success() {
                    let text = resp.text().unwrap_or_default();
                    return Err(anyhow!("API HTTP {status}：{}", truncate(&text, 200)));
                }
                return resp.json::<serde_json::Value>().context("解析 API 响应失败");
            }
            Err(err) => {
                last_error = err.to_string();
                if attempt + 1 < RETRY_ATTEMPTS {
                    std::thread::sleep(backoff_delay(attempt));
                    continue;
                }
            }
        }
    }
    Err(anyhow!("API 重试后仍失败：{last_error}"))
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        format!("{}…", &text[..max])
    }
}

/// 一次调用的 token 用量：原生口 usage.input/output_tokens，
/// OpenAI 兼容口 usage.prompt/completion_tokens（两种字段名都认）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    fn from_value(value: &serde_json::Value) -> Self {
        let pick = |names: [&str; 2]| names.iter().filter_map(|n| value[*n].as_u64()).next().unwrap_or(0);
        Usage {
            input_tokens: pick(["input_tokens", "prompt_tokens"]),
            output_tokens: pick(["output_tokens", "completion_tokens"]),
        }
    }
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
    }
}

/// OCR 附带文字提示（需求口径）：繁体不转简体，古文按从右至左、从上至下阅读顺序输出；
/// 敏感信息（身份证/车牌/门牌等）不做识别标注——数据集不能收录个人信息。
pub const DEFAULT_OCR_TEXT_PROMPT: &str = "繁体字不转为简体，古文牌匾，楹联，碑文，需按古文阅读顺序（从右至左、从上至下）输出。视频中如出现敏感信息（如身份证、车牌、门牌），不需要识别标注，直接跳过";

/// env QWEN_OCR_TEXT_PROMPT 可整体覆盖（留空字符串则不发送提示）。
/// 优先级：CLI --prompt-file > 本 env > 内置默认（解析在 main.rs）。
pub fn ocr_text_prompt() -> Option<String> {
    match std::env::var("QWEN_OCR_TEXT_PROMPT") {
        Ok(value) => (!value.trim().is_empty()).then(|| value.trim().to_string()),
        Err(_) => Some(DEFAULT_OCR_TEXT_PROMPT.to_string()),
    }
}

/// 一次 OCR 调用：text_prompt 为最终生效的提示词（None = 不发送）
/// VLM 单次输出的 token 上限。复核要逐框回填文字/置信度/字幕位，每个框约 50-60 token；
/// 上限 1024 时 20+ 框的画面输出被截断（finish_reason=length），JSON 解析必然失败。
pub const VLM_MAX_TOKENS: u32 = 8192;

/// OCR 单帧失败的两类处置：
/// - Fatal：传输/鉴权/响应形状问题——切块也会同样失败，整帧直接失败；
/// - Unstructured：模型**有输出**但结构化不出文字块——密排画面（整面墙的证书、
///   满屏弹幕）的典型表现：输出过长被截断（finish_reason=length），或输出完整但
///   JSON 结构坏了、服务端返回空 words_info。可切块重试。
#[derive(Debug)]
pub enum OcrFailure {
    Fatal(anyhow::Error),
    Unstructured {
        finish: String,
        /// 模型原始文本输出的字符数（>0 说明模型确实识别出了文字）
        output_chars: usize,
        usage: Usage,
    },
}

impl OcrFailure {
    pub fn reason(&self) -> String {
        match self {
            OcrFailure::Fatal(err) => err.to_string(),
            OcrFailure::Unstructured { finish, output_chars, .. } => {
                format!("模型输出结构化失败（finish_reason={finish}，原始输出 {output_chars} 字符，文字块为 0）")
            }
        }
    }

    pub fn usage(&self) -> Usage {
        match self {
            OcrFailure::Fatal(_) => Usage::default(),
            OcrFailure::Unstructured { usage, .. } => *usage,
        }
    }
}

impl std::fmt::Display for OcrFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason())
    }
}

/// 模型原始文本输出是否表示「这帧确实没有文字」：去掉 JSON 围栏与空白后为空串或
/// `[]` 才算。其余形态（哪怕 words_info 为空）都说明模型输出了内容、只是没结构化成
/// 功——绝不能当成 0 框的有效结果落盘（会被断点续跑永久 skip，表现为「这帧没标注」）。
pub fn is_empty_ocr_output(raw: &str) -> bool {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("```json").or_else(|| trimmed.strip_prefix("```")).unwrap_or(trimmed);
    let trimmed = trimmed.trim().trim_end_matches("```").trim();
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.is_empty() || compact == "[]"
}

pub fn call_ocr(cfg: &ApiConfig, image_b64: &str, text_prompt: Option<&str>) -> Result<(Vec<OcrWord>, Usage), OcrFailure> {
    let mut content = vec![serde_json::json!({
        "image": format!("data:image/jpeg;base64,{image_b64}"),
        "min_pixels": 3072,
        "max_pixels": 8388608,
        "enable_rotate": false
    })];
    if let Some(prompt) = text_prompt {
        content.push(serde_json::json!({ "type": "text", "text": prompt }));
    }
    let body = serde_json::json!({
        "model": cfg.ocr_model,
        "input": {
            "messages": [{
                "role": "user",
                "content": content
            }]
        },
        "parameters": { "ocr_options": { "task": "advanced_recognition" } }
    });

    let value = request_with_retry(&cfg.ocr_url(), &cfg.api_key, &body).map_err(OcrFailure::Fatal)?;
    let usage = Usage::from_value(&value["usage"]);
    let output = &value["output"];
    let choices = output["choices"]
        .as_array()
        .ok_or_else(|| OcrFailure::Fatal(anyhow!("OCR 响应缺少 output.choices")))?;
    let first = choices.first().ok_or_else(|| OcrFailure::Fatal(anyhow!("OCR 响应 choices 为空")))?;
    let finish = first["finish_reason"].as_str().unwrap_or("stop").to_string();
    // 模型的原始文本输出：结构化失败时识别出的文字只在这里，words_info 是空的
    let raw_output: String = first["message"]["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let output_chars = raw_output.chars().count();
    if finish == "length" {
        return Err(OcrFailure::Unstructured { finish, output_chars, usage });
    }
    if finish != "stop" && !finish.is_empty() {
        return Err(OcrFailure::Fatal(anyhow!("OCR finish_reason={finish}")));
    }
    let content = first["message"]["content"]
        .as_array()
        .ok_or_else(|| OcrFailure::Fatal(anyhow!("OCR 响应缺少 message.content")))?;
    let mut words = Vec::new();
    for block in content {
        let infos = block["ocr_result"]["words_info"].as_array();
        for info in infos.into_iter().flatten() {
            let text = info["text"].as_str().unwrap_or("").to_string();
            let location: Vec<f64> = info["location"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|v| v.as_f64()).collect())
                .unwrap_or_default();
            if text.trim().is_empty() || location.len() < 8 {
                continue;
            }
            words.push(OcrWord { text, location });
        }
    }
    if words.is_empty() && !is_empty_ocr_output(&raw_output) {
        return Err(OcrFailure::Unstructured { finish, output_chars, usage });
    }
    Ok((words, usage))
}

#[derive(Debug, Clone)]
pub struct OcrWord {
    pub text: String,
    /// 8 点 [x1,y1,x2,y2,...]
    pub location: Vec<f64>,
}

/// 一次 VLM 调用：返回 (模型输出文本 choices[0].message.content, 本次 token 用量)
pub fn call_vlm(cfg: &ApiConfig, prompt: &str, image_b64: &str) -> Result<(String, Usage)> {
    let body = serde_json::json!({
        "model": cfg.vlm_model,
        "temperature": 0.0,
        "max_tokens": VLM_MAX_TOKENS,
        "enable_thinking": false,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": prompt },
                { "type": "image_url", "image_url": { "url": format!("data:image/jpeg;base64,{image_b64}") } }
            ]
        }]
    });

    let value = request_with_retry(&cfg.vlm_url(), &cfg.api_key, &body)?;
    let usage = Usage::from_value(&value["usage"]);
    let choice = &value["choices"][0];
    // 截断的 JSON 必然解析失败；显式报「被截断」比「EOF while parsing」可行动得多
    let finish = choice["finish_reason"].as_str().unwrap_or("stop");
    if finish == "length" {
        anyhow::bail!("VLM 输出被截断（finish_reason=length，上限 {VLM_MAX_TOKENS} token）——单次复核的框数过多");
    }
    let content = choice["message"]["content"]
        .as_str()
        .ok_or_else(|| anyhow!("VLM 响应缺少 message.content"))?;
    Ok((content.to_string(), usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_url_derives_from_base_host() {
        let cfg = ApiConfig {
            api_key: "k".into(),
            base_url: "https://host.example/compatible-mode/v1".into(),
            ocr_model: "m".into(),
            vlm_model: "m".into(),
        };
        assert_eq!(cfg.ocr_url(), "https://host.example/api/v1/services/aigc/multimodal-generation/generation");
        assert_eq!(cfg.vlm_url(), "https://host.example/compatible-mode/v1/chat/completions");
    }

    #[test]
    fn backoff_sequence_is_1_2_4() {
        assert_eq!(backoff_delay(0), Duration::from_secs(1));
        assert_eq!(backoff_delay(1), Duration::from_secs(2));
        assert_eq!(backoff_delay(2), Duration::from_secs(4));
    }

    #[test]
    fn empty_ocr_output_only_for_truly_empty_model_text() {
        // 真没字：空串 / 空数组（可带 JSON 围栏与空白）
        for raw in ["", "   ", "[]", "[ ]", "```json\n[]\n```", "```\n\n[]\n\n```"] {
            assert!(is_empty_ocr_output(raw), "{raw:?} 应判为空输出");
        }
        // 模型输出了内容（哪怕结构坏了）：绝不能判空
        for raw in [
            "```json\n[\"备\", 30, 182]\n```",
            "[{\"rotate_rect\": [30, 182, 27, 60, 90], \"text\": \"物馆证书\"}]",
            "图中没有文字",
        ] {
            assert!(!is_empty_ocr_output(raw), "{raw:?} 不应判为空输出");
        }
    }

    #[test]
    fn usage_reads_both_field_name_conventions() {
        let native = serde_json::json!({ "input_tokens": 100, "output_tokens": 20 });
        let openai = serde_json::json!({ "prompt_tokens": 7, "completion_tokens": 3 });
        let missing = serde_json::json!({});
        let mut total = Usage::from_value(&native);
        total += Usage::from_value(&openai);
        assert_eq!(total, Usage { input_tokens: 107, output_tokens: 23 });
        assert_eq!(Usage::from_value(&missing), Usage::default());
    }
}
