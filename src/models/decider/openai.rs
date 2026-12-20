//! Single-turn JSON decisions over generative HTTP protocols.
use super::*;

fn text(parts: &Value) -> Option<&str> {
    parts
        .as_array()?
        .iter()
        .filter(|part| part["thought"] != true)
        .find_map(|part| part["text"].as_str())
}

pub(super) async fn send(
    http: &vision::Http,
    wire: WireProtocol,
    prompt: String,
    images: Vec<String>,
) -> Result<Value, ModelError> {
    let invalid = || ModelError::Protocol("Missing or incomplete decision".into());
    let response;
    let answer = match wire {
        WireProtocol::OpenAiChat => return http.structured(prompt, images).await,
        WireProtocol::OpenAiResponses => {
            response = http
                .post(
                    "/responses",
                    json!({
                        "model":http.model, "input":decisions::input(prompt,images),
                        "text":{"format":{"type":"json_object"}}, "stream":false, "store":false
                    }),
                )
                .await?;
            if response.get("status").is_some_and(|s| s != "completed") {
                return Err(invalid());
            }
            response["output"]
                .as_array()
                .and_then(|output| output.iter().find_map(|item| text(&item["content"])))
                .or_else(|| response["output_text"].as_str())
        }
        WireProtocol::AnthropicMessages => {
            let mut content = vec![json!({"type":"text","text":prompt})];
            content.extend(images.iter().map(|image|json!({"type":"image","source":{
                "type":"base64","media_type":"image/png","data":image.trim_start_matches("data:image/png;base64,")
            }})));
            response = http
                .post(
                    "/messages",
                    json!({
                        "model":http.model,"messages":[{"role":"user","content":content}],
                        "max_tokens":512,"stream":false
                    }),
                )
                .await?;
            if response
                .get("stop_reason")
                .is_some_and(|s| s != "end_turn" && s != "stop_sequence")
            {
                return Err(invalid());
            }
            text(&response["content"])
        }
        WireProtocol::GeminiHttp => {
            let mut parts = vec![json!({"text":prompt})];
            parts.extend(images.iter().map(|image| {
                json!({"inlineData":{
                    "mimeType":"image/png","data":image.trim_start_matches("data:image/png;base64,")
                }})
            }));
            response = http
                .post(
                    "",
                    json!({
                        "contents":[{"role":"user","parts":parts}],
                        "generationConfig":{"responseMimeType":"application/json","temperature":0}
                    }),
                )
                .await?;
            let candidate = &response["candidates"][0];
            if candidate.get("finishReason").is_some_and(|s| s != "STOP") {
                return Err(invalid());
            }
            text(&candidate["content"]["parts"])
        }
        _ => return Err(ModelError::Config("Unsupported decision protocol".into())),
    };
    vision::parse_json(answer.ok_or_else(invalid)?)
}

pub(super) fn cloud(response: Value) -> Result<Verdict, ModelError> {
    let invalid = || ModelError::Protocol("Invalid cloud verification verdict".into());
    let Some(label) = response.get("verdict") else {
        return serde_json::from_value(response).map_err(|_| invalid());
    };
    let reason = response["reason"]
        .as_str()
        .map(str::trim)
        .filter(|s| valid(s, 4000))
        .ok_or_else(invalid)?
        .to_owned();
    match label
        .as_str()
        .ok_or_else(invalid)?
        .to_ascii_lowercase()
        .as_str()
    {
        "confirmed" => Ok(Verdict::Confirmed { reason }),
        "contradicted" => Ok(Verdict::Contradicted { reason }),
        "uncertain" => Ok(Verdict::Uncertain { reason }),
        _ => Err(invalid()),
    }
}
