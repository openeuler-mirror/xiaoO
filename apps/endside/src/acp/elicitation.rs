use agent_client_protocol::schema::v1 as acp;
use serde_json::Value;
use xiaoo_shared::gateway::{
    controlled_delegation::{
        parse_tool_input, validate_question_input, AnswerItem, AskUserQuestionInput,
        AskUserQuestionOutput, ConfirmAnswer, QuestionItem,
    },
    controlled_session::SessionCredentials,
};

const ANSWER_CHARS: u32 = 4096;
// Keep the complete JSON result below the runtime's file-backed truncation threshold.
const FORM_OUTPUT_BYTES: usize = 32 * 1024;

pub(crate) struct QuestionForm {
    credentials: SessionCredentials,
    questions: Vec<QuestionItem>,
    pub schema: acp::ElicitationSchema,
}

impl QuestionForm {
    pub fn from_tool(input: &Value, credentials: &SessionCredentials) -> Option<Self> {
        if credentials.contains(input) {
            return None;
        }
        let input = parse_tool_input::<AskUserQuestionInput>(input).ok()?;
        if !validate_question_input(&input).result {
            return None;
        }
        let mut schema = acp::ElicitationSchema::new();
        for (index, question) in input.questions.iter().enumerate() {
            let name = field_name(index);
            let property = match question {
                QuestionItem::Confirm { prompt } => acp::ElicitationPropertySchema::Boolean(
                    acp::BooleanPropertySchema::new().title(prompt.clone()),
                ),
                QuestionItem::TextInput {
                    is_secret: true, ..
                } => return None,
                QuestionItem::TextInput { prompt, .. } => {
                    acp::ElicitationPropertySchema::String(text_property(prompt))
                }
                QuestionItem::Choice {
                    prompt,
                    options,
                    allow_custom_input,
                } => {
                    let mut property = text_property(prompt);
                    if !allow_custom_input {
                        property = property.enum_values(options.clone());
                    }
                    acp::ElicitationPropertySchema::String(property)
                }
            };
            schema = schema.property(name, property, true);
        }
        Some(Self {
            schema,
            questions: input.questions,
            credentials: credentials.clone(),
        })
    }

    pub fn answer(self, response: acp::CreateElicitationResponse) -> Option<String> {
        use acp::ElicitationContentValue::{Boolean, String as Text};
        let acp::ElicitationAction::Accept(accept) = response.action else {
            return None;
        };
        let mut content = accept.content?;
        if content.len() != self.questions.len() {
            return None;
        }
        let mut answers = Vec::new();
        for (index, question) in self.questions.into_iter().enumerate() {
            let answer = match (question, content.remove(&field_name(index))?) {
                (QuestionItem::Confirm { prompt }, Boolean(value)) => AnswerItem::Confirm {
                    prompt,
                    answer: ConfirmAnswer::from(value),
                },
                (QuestionItem::TextInput { prompt, .. }, Text(value))
                    if value.chars().count() <= ANSWER_CHARS as usize =>
                {
                    AnswerItem::Text {
                        prompt,
                        value: Some(value),
                        display_value: None,
                    }
                }
                (
                    QuestionItem::Choice {
                        prompt,
                        options,
                        allow_custom_input,
                    },
                    Text(value),
                ) if value.chars().count() <= ANSWER_CHARS as usize
                    && (allow_custom_input || options.contains(&value)) =>
                {
                    AnswerItem::Choice {
                        prompt,
                        value: Some(value),
                    }
                }
                _ => return None,
            };
            answers.push(answer);
        }
        let output = serde_json::to_value(AskUserQuestionOutput { answers }).ok()?;
        if self.credentials.contains(&output) {
            return None;
        }
        let encoded = output.to_string();
        (encoded.len() <= FORM_OUTPUT_BYTES).then_some(encoded)
    }
}

fn field_name(index: usize) -> String {
    format!("question_{}", index + 1)
}

fn text_property(prompt: &str) -> acp::StringPropertySchema {
    acp::StringPropertySchema::new()
        .title(prompt.to_owned())
        .max_length(ANSWER_CHARS)
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/acp/elicitation_test.rs"]
mod tests;
