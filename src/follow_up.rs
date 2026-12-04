use crate::elicitation_form::FormSchema;
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::time::Instant;

const FENCE: &str = "```acp-local-ide-question\n";
const MAX_REPLY: usize = 32 * 1024;

pub(crate) fn request(text: &str) -> Result<Option<&str>> {
    let trimmed = text.trim_start();
    let Some(body) = trimmed.strip_prefix("/question") else {
        return Ok(None);
    };
    if !body.is_empty() && !body.starts_with(char::is_whitespace) {
        return Ok(None);
    }
    let body = body.trim_start();
    ensure!(
        !body.trim().is_empty() && !body.starts_with(['/', '!']),
        "/question に続けて、確認したい作業を文章で入力してください。"
    );
    Ok(Some(body))
}

pub(crate) fn prompt(body: &str) -> String {
    let example = serde_json::json!({
        "question":"What should I use?",
        "schema":{
            "type":"object",
            "properties":{
                "choice":{"type":"string", "title":"Choice", "enum":["A","B"]},
                "note":{"type":"string", "title":"Note"}
            },
            "required":["choice"]
        }
    });
    let guide = concat!(
        "Before taking action that requires clarification, ask the user in their language. ",
        "Use the native question form if available. Otherwise end the reply with one ",
        "acp-local-ide-question fenced JSON block. Do not act until the user replies. ",
        "Use this structure, adapting the question, field names, labels and options. ",
        "Use a string with enum for a choice and a string without enum for free text. ",
        "Ask only for information needed for the task, never credentials or secrets."
    );
    format!("{body}\n\n[ACP Local IDE]\n{guide}\n{FENCE}{example}\n```\n[/ACP Local IDE]")
}

#[derive(Clone, Default)]
pub(crate) struct Capture {
    tail: String,
}

impl Capture {
    pub(crate) fn update(&mut self, update: &Value) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                if let Some(chunk) = update.pointer("/content/text").and_then(Value::as_str) {
                    if chunk.len() >= MAX_REPLY {
                        self.tail.clear();
                        self.tail.push('\u{fffd}');
                        let start = chunk.ceil_char_boundary(chunk.len() - MAX_REPLY + 3);
                        self.tail.push_str(&chunk[start..]);
                        return;
                    }
                    self.tail.push_str(chunk);
                    if self.tail.len() > MAX_REPLY {
                        let cut = self
                            .tail
                            .ceil_char_boundary(self.tail.len() - MAX_REPLY + 3);
                        // Leave a prefix so a truncated fragment cannot look like a
                        // fence at the very start of a message.
                        self.tail.replace_range(..cut, "\u{fffd}");
                    }
                }
            }
            Some("tool_call" | "tool_call_update") => self.tail.clear(),
            _ => {}
        }
    }

    pub(crate) fn finish(self, id: &str, expires: Instant) -> Option<Question> {
        let tail = self.tail.replace("\r\n", "\n");
        let ended = tail.trim_end().strip_suffix("\n```")?;
        let block = ended.strip_prefix(FENCE).or_else(|| {
            ended
                .rsplit_once(&format!("\n{FENCE}"))
                .map(|(_, block)| block)
        })?;
        let envelope: Envelope = serde_json::from_str(block).ok()?;
        if envelope.question.trim().is_empty() || envelope.question.len() > 16 * 1024 {
            return None;
        }
        let form = FormSchema::parse(&envelope.schema).ok()?;
        Some(Question {
            id: id.to_owned(),
            message: envelope.question,
            schema: envelope.schema,
            form,
            expires,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn block(id: &str) -> String {
        format!(
            "{}{}\n```",
            FENCE,
            json!({
                "id": id, "question": "色を選んでください。",
                "schema": {"type":"object","properties":{"色":{"type":"string","enum":["青","赤"]},
                           "注記":{"type":"string"}},"required":["色","注記"]}
            })
        )
    }

    fn message(capture: &mut Capture, text: &str) {
        capture.update(&json!({"sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":text}}));
    }

    #[test]
    fn captures_only_a_terminal_form_bound_to_this_turn_and_validates_answers() {
        let mut capture = Capture::default();
        let response = block("model-rewritten-id");
        message(&mut capture, "作業前に確認します。\n");
        message(&mut capture, &response[..20]);
        message(&mut capture, &response[20..]);
        let expires = Instant::now() + Duration::from_secs(10);
        let question = capture.finish("current", expires).unwrap();
        assert!(question.current("current"));
        assert!(!question.current("other"));
        assert!(question.answer("accept", Some(json!({"色":"青"}))).is_err());
        assert!(
            question
                .answer("accept", Some(json!({"色":"緑","注記":"メモ"})))
                .is_err()
        );
        assert!(question.answer("cancel", Some(json!({}))).is_err());
        assert!(question.answer("decline", None).unwrap().is_none());
        assert!(
            question
                .answer("accept", Some(json!({"色":"青","注記":"メモ"})))
                .unwrap()
                .unwrap()
                .contains("メモ")
        );
        let expired = Question {
            expires: Instant::now(),
            ..question
        };
        assert!(!expired.current("current"));
    }

    #[test]
    fn captures_crlf_fences_even_when_line_endings_span_chunks() {
        let response = format!("作業前に確認します。\n{}", block("model-id")).replace('\n', "\r\n");
        let mut capture = Capture::default();
        for chunk in response.split_inclusive('\r') {
            message(&mut capture, chunk);
        }
        let question = capture.finish("turn-id", Instant::now()).unwrap();
        assert_eq!(question.id, "turn-id");
        assert_eq!(question.message, "色を選んでください。");
    }

    #[test]
    fn ignores_code_examples_malformed_output_and_forms_before_tool_activity() {
        let wire = prompt("Clarify");
        assert!(wire.starts_with("Clarify\n\n[ACP Local IDE]\n"));
        assert!(wire.contains("\n```acp-local-ide-question\n{"));
        let mut capture = Capture::default();
        message(&mut capture, &block("id"));
        message(&mut capture, "\nMore conversation.");
        assert!(capture.finish("id", Instant::now()).is_none());
        let mut capture = Capture::default();
        message(&mut capture, &block("id"));
        capture.update(&json!({"sessionUpdate":"tool_call","toolCallId":"work"}));
        assert!(capture.finish("id", Instant::now()).is_none());
        let mut capture = Capture::default();
        message(
            &mut capture,
            "```acp-local-ide-question\n{invalid JSON}\n```",
        );
        assert!(capture.finish("id", Instant::now()).is_none());
        assert!(request("/question /usage").is_err());
        assert!(request("/question").is_err());
        assert_eq!(
            request("/question 確認してください").unwrap(),
            Some("確認してください")
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    // The live turn supplies the identity even if the model adds an ID.
    #[serde(default, rename = "id")]
    _agent_id: Option<String>,
    question: String,
    schema: Value,
}

#[derive(Clone)]
pub(crate) struct Question {
    pub id: String,
    pub message: String,
    pub schema: Value,
    form: FormSchema,
    expires: Instant,
}

impl Question {
    pub(crate) fn current(&self, id: &str) -> bool {
        self.id == id && self.expires > Instant::now()
    }

    pub(crate) fn answer(&self, action: &str, content: Option<Value>) -> Result<Option<String>> {
        match (action, content) {
            ("accept", Some(content)) => {
                self.form.validate_answer(&content)?;
                Ok(Some(format!(
                    "確認質問への回答\n{}",
                    serde_json::to_string(&content)?
                )))
            }
            ("decline" | "cancel", None) => Ok(None),
            _ => bail!("invalid question action"),
        }
    }
}
