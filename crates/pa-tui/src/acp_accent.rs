use ratatui::style::Color;
use serde_json::Value;

pub(crate) fn acp_accent_color(model: Option<&str>) -> Option<Color> {
    match model?.strip_prefix("acp/")?.split('/').next()? {
        "claude" => Some(Color::Rgb(217, 119, 87)),
        "agy" => Some(Color::Rgb(91, 156, 246)),
        _ => None,
    }
}

/// Normalize the string and object forms of a model on the daemon wire.
pub(crate) fn wire_model_selector(model: &Value) -> Option<String> {
    if let Some(selector) = model.as_str() {
        return Some(selector.to_owned());
    }
    let provider = model.get("provider")?.as_str()?;
    let id = model.get("id").or_else(|| model.get("modelId"))?.as_str()?;
    Some(format!("{provider}/{id}"))
}

#[cfg(test)]
mod tests {
    use super::{acp_accent_color, wire_model_selector};
    use ratatui::style::Color;
    use serde_json::json;

    #[test]
    fn accents_match_only_known_acp_adapter_segments() {
        let orange = Some(Color::Rgb(217, 119, 87));
        let blue = Some(Color::Rgb(91, 156, 246));
        for (model, expected) in [
            (json!("acp/claude"), orange),
            (json!({"provider": "acp", "id": "claude/sonnet"}), orange),
            (json!("acp/agy"), blue),
            (json!({"provider": "acp", "modelId": "agy/gemini"}), blue),
            (json!("anthropic/claude"), None),
            (json!("acp/claudette"), None),
            (json!(null), None),
        ] {
            assert_eq!(
                acp_accent_color(wire_model_selector(&model).as_deref()),
                expected,
                "{model}"
            );
        }
    }
}
