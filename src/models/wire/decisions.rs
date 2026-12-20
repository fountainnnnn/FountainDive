//! OpenAI Decisions uses the Responses-style input and named question and answer arrays.
use crate::models::{
    ModelError,
    decider::{Criteria, MATCH_LEVELS, candidate_id, questions},
    motor::vision::Http,
};
use serde_json::{Value, json};

pub(in crate::models) fn input(text: String, images: Vec<String>) -> Value {
    if images.is_empty() {
        return Value::String(text);
    }
    let mut content = vec![json!({"type":"input_text","text":text})];
    content.extend(
        images
            .into_iter()
            .map(|url| json!({"type":"input_image","image_url":url})),
    );
    json!([{"role":"user","content":content}])
}

pub(in crate::models) async fn send(
    http: &Http,
    mut state: Value,
    images: Vec<String>,
) -> Result<Value, ModelError> {
    let mut items = Vec::new();
    for question in questions(&mut state)? {
        let mut item = json!({"name":question.name,"instructions":question.instructions});
        match question.criteria {
            Criteria::Predicate => item["type"] = json!("predicate"),
            Criteria::Choice(options) => {
                item["type"] = json!("choice");
                item["choices"] = options
                    .iter()
                    .enumerate()
                    .map(|(i, label)| json!({"value":candidate_id(i),"description":label}))
                    .collect();
            }
            Criteria::Score => {
                item["type"] = json!("score");
                item["levels"] = MATCH_LEVELS
                    .iter()
                    .map(|label| json!({"label":label}))
                    .collect();
            }
        }
        items.push(item);
    }
    let body =
        json!({"model":http.model,"input":input(state.to_string(),images),"questions":items});
    let mut response = http.post("/decisions", body).await?;
    let invalid = || ModelError::Protocol("Expected uniquely named decision answers".into());
    let answers = response
        .get_mut("answers")
        .and_then(Value::as_array_mut)
        .ok_or_else(invalid)?;
    let mut named = serde_json::Map::new();
    for answer in answers.drain(..) {
        let name = answer["name"].as_str().ok_or_else(invalid)?.to_owned();
        if named.insert(name, answer).is_some() {
            return Err(invalid());
        }
    }
    response["answers"] = Value::Object(named);
    Ok(response)
}
