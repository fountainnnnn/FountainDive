//! The original bridge has separate endpoints and a two-frame shorthand.
use super::*;

pub(super) async fn send(
    http: &vision::Http,
    mut data: Value,
    images: Vec<String>,
) -> Result<Value, ModelError> {
    if data["mode"] != "verify_frames" {
        data["images"] = Value::Array(images.into_iter().map(Value::String).collect());
        return http.post("/decider", data).await;
    }
    let effect = &data["expected_effect"];
    http.post(
        "/systemone",
        json!({
            "state":{"goal":effect},"before":images[0],"after":images[1],
            "questions":{"effect":{"noul":effect},"stop":{"noul":data["stop_condition"]}}
        }),
    )
    .await
}
