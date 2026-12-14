//! Model-parameter definitions for rows that have no synced parameters
//! blob (the embedded datasheet carries pricing and capabilities only). The
//! shape matches Bifrost's model-parameters datasheet, which the Console's
//! playground renders.

use serde_json::{Map, Value, json};

use crate::Row;

const TEMPERATURE_HELP: &str = "What sampling temperature to use. Higher values like 0.8 will make the output more random, while lower values like 0.2 will make it more focused and deterministic.";
const MAX_TOKENS_HELP: &str = "The maximum number of tokens that can be generated in the Result.";
const TOP_P_HELP: &str = "An alternative to sampling with temperature, called nucleus sampling, where the model considers the results of the tokens with top_p probability mass. So 0.1 means only the tokens comprising the top 10% probability mass are considered.";
const STOP_HELP: &str = "Custom text sequences that will cause the model to stop generating.";
const STREAM_HELP: &str = "The stream parameter in the API controls whether the response is sent in incremental updates, like tokenized data as it's generated, or as a complete result in one go.";

/// A parameters blob generated from a pricing row.
pub fn generated_blob(row: &Row) -> Map<String, Value> {
    let mut blob = Map::new();
    let max_out = row
        .u("max_output_tokens")
        .or_else(|| row.u("max_tokens"))
        .unwrap_or(8192)
        .max(1);
    let anthropic = row.provider == "anthropic";
    let mut params = vec![json!({
        "id": "promptTools",
        "label": "Prompt Tools (Functions)",
        "helpText": "A list of tools the model may call.",
        "type": "select"
    })];
    if row.mode != "embedding" {
        params.push(json!({
            "id": "temperature", "label": "Temperature", "helpText": TEMPERATURE_HELP,
            "type": "number", "default": if anthropic { 0.7 } else { 1.0 },
            "range": {"min": 0, "max": if anthropic { 1 } else { 2 }, "step": 0.01}
        }));
        params.push(json!({
            "id": "max_tokens", "label": "Max Tokens", "helpText": MAX_TOKENS_HELP,
            "type": "number", "default": max_out.min(4096),
            "range": {"min": 1, "max": max_out}
        }));
        params.push(json!({
            "id": "top_p", "label": "Top P", "helpText": TOP_P_HELP,
            "type": "number", "default": 1, "range": {"min": 0, "max": 1, "step": 0.01}
        }));
        params.push(json!({
            "id": if anthropic { "stop_sequences" } else { "stop" },
            "label": "Stop", "helpText": STOP_HELP, "type": "array",
            "array": {"type": "text", "maxElements": 4, "minElements": 1}
        }));
        params.push(json!({
            "id": "stream", "label": "Stream", "helpText": STREAM_HELP,
            "type": "boolean", "default": false
        }));
    }
    blob.insert("model_parameters".into(), Value::Array(params));
    blob.insert("mode".into(), json!(row.mode));
    blob.insert("base_model".into(), json!(row.base_model()));
    for k in [
        "max_input_tokens",
        "max_output_tokens",
        "max_tokens",
        "supports_vision",
        "supports_function_calling",
        "supports_reasoning",
    ] {
        if let Some(v) = row.data.get(k) {
            blob.insert(k.into(), v.clone());
        }
    }
    blob
}
