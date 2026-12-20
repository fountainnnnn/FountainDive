//! Ollama uses bare image data alongside the text of a user message.
use super::*;

pub(super) async fn send(
    http: &vision::Http,
    prompt: String,
    images: Vec<String>,
) -> Result<Value, ModelError> {
    let mut message = json!({"role":"user","content":prompt});
    if !images.is_empty() {
        message["images"] = json!(
            images
                .iter()
                .map(|url| url.trim_start_matches("data:image/png;base64,"))
                .collect::<Vec<_>>()
        );
    }
    let response = http
        .post(
            "",
            json!({
                "model":http.model,
                "messages":[message],
                "format":"json",
                "stream":false,
                "options":{"temperature":0}
            }),
        )
        .await?;
    if response["done"] == false || response["done_reason"] == "length" {
        return Err(ModelError::Protocol("Incomplete Ollama decision".into()));
    }
    vision::parse_json(
        response["message"]["content"]
            .as_str()
            .ok_or_else(|| ModelError::Protocol("Invalid Ollama decision".into()))?,
    )
}
