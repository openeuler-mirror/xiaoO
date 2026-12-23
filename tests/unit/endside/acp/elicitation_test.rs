use super::*;
use serde_json::json;

#[test]
fn form_answers_are_limited_by_unicode_code_points() {
    let limit = ANSWER_CHARS as usize;
    let at_limit = "答".repeat(limit);
    assert!(at_limit.len() > limit);
    let over_limit = format!("{at_limit}答");

    for question in [
        json!({"kind": "text_input", "prompt": "Enter an answer"}),
        json!({
            "kind": "choice",
            "prompt": "Choose or enter an answer",
            "options": ["First", "Second"],
            "allow_custom_input": true,
        }),
    ] {
        let input = json!({"questions": [question]});
        let answer = |value: &str| {
            let form = QuestionForm::from_tool(&input, &Default::default()).unwrap();
            let response = serde_json::from_value(json!({
                "action": "accept",
                "content": {"question_1": value},
            }))
            .unwrap();
            form.answer(response)
        };
        let output: Value = serde_json::from_str(&answer(&at_limit).unwrap()).unwrap();
        assert_eq!(output["answers"][0]["value"], at_limit);
        assert!(answer(&over_limit).is_none());
    }
}
