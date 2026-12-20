//! SystemOne sends shared state and named questions. Text-only engines
//! expect the images field to be absent.
use crate::models::{
    ModelError,
    decider::{Criteria, MATCH_LEVELS, candidate_id, questions},
    motor::vision::Http,
};
use serde_json::{Value, json};

pub(in crate::models) async fn send(
    http: &Http,
    mut state: Value,
    images: Vec<String>,
) -> Result<Value, ModelError> {
    let mut named = json!({});
    for question in questions(&mut state)? {
        let mut item = json!({"instructions":question.instructions});
        match question.criteria {
            Criteria::Predicate => item["type"] = json!("noul"),
            Criteria::Choice(options) => {
                item["type"] = json!("choice");
                let mut criteria = json!({});
                for (i, label) in options.iter().enumerate() {
                    criteria[candidate_id(i)] = label.clone();
                }
                item["criteria"] = criteria;
            }
            Criteria::Score => {
                item["type"] = json!("score");
                item["criteria"] = json!(MATCH_LEVELS);
            }
        }
        named[question.name] = item;
    }
    let mut body = json!({"model":http.model,"state":state,"questions":named});
    if !images.is_empty() {
        body["images"] = Value::Array(images.into_iter().map(Value::String).collect());
    }
    http.post("/systemone", body).await
}
