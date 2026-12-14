//! Keep only bounded, displayable tasks. Never persist the raw tool arguments.
use serde_json::{Value, json};

pub(crate) fn snapshot(entries: &Value) -> Option<Value> {
    let entries = entries.as_array()?;
    let tasks: Vec<_> = entries
        .iter()
        .filter_map(|item| {
            let text = ["title", "step", "content", "text", "description"]
                .iter()
                .find_map(|k| item[*k].as_str().map(str::trim).filter(|s| !s.is_empty()))
                .or_else(|| item.as_str().map(str::trim).filter(|s| !s.is_empty()))?;
            let status = match item["status"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "completed" | "complete" | "done" | "finished" => "completed",
                "in_progress" | "inprogress" | "in-progress" | "running" | "active" => "running",
                "blocked" | "failed" => "blocked",
                "cancelled" | "canceled" | "skipped" => "skipped",
                _ => "pending",
            };
            Some(json!({"text":text.chars().take(512).collect::<String>(), "status":status}))
        })
        .take(128)
        .collect();
    // An explicit empty list clears the plan. Ignore malformed replacements.
    (entries.is_empty() || !tasks.is_empty()).then_some(Value::Array(tasks))
}

pub(crate) fn from_input(input: &Value) -> Option<Value> {
    ["steps", "todos", "plan", "tasks"]
        .iter()
        .find_map(|k| snapshot(&input[*k]))
}

pub(crate) fn is_plan(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "update_steps" | "update_plan" | "todowrite" | "todo_write" | "write_todos"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_normalize_without_private_fields() {
        for (key, label) in [("todos", "content"), ("plan", "step"), ("steps", "title")] {
            let input = json!({(key):[{(label):"  First ", "status":"done", "secret":"hidden"},
                {(label):"Next", "status":"inProgress"}, {}, null]});
            assert_eq!(
                from_input(&input),
                Some(json!([{"text":"First","status":"completed"},
                {"text":"Next","status":"running"}]))
            );
        }
        assert_eq!(snapshot(&json!([])), Some(json!([])));
        assert_eq!(snapshot(&json!([{}])), None);
    }
}
