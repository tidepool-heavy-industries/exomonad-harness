use crate::{
    model::{CallId, Effort},
    turn::JobOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Wire-faithful item; unknown fields survive replay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Item(pub Value);

/// One hash identifies identical canonical item bytes across request branches.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct ItemHash(pub String);

/// The wire input keeps freeform text distinct from JSON function arguments.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolInput {
    Function(Value),
    Custom(String),
    /// A call with usable identity but arguments that cannot be dispatched.
    /// Preserve the original argument field for exact issuance and replay.
    InvalidFunction {
        arguments: Option<Value>,
        reason: FunctionArgumentError,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FunctionArgumentError {
    #[error("missing function arguments")]
    Missing,
    #[error("function arguments are not valid JSON")]
    InvalidJson,
    #[error("function arguments must be an object")]
    NotObject,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub call_id: CallId,
    pub name: String,
    pub input: ToolInput,
    pub execution: ToolExecution,
}

/// Scheduling selected by the returned invocation, independent of the declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolExecution {
    Synchronous,
    Asynchronous,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Function,
    Custom,
}

impl ToolInput {
    pub fn kind(&self) -> ToolKind {
        match self {
            Self::Function(_) | Self::InvalidFunction { .. } => ToolKind::Function,
            Self::Custom(_) => ToolKind::Custom,
        }
    }
}

impl Item {
    /// Construct ordinary authored user text; admission and provenance remain
    /// the responsibility of the receiving runtime.
    pub fn user_text(text: impl Into<String>) -> Self {
        Self(json!({"type":"message","role":"user","content":text.into()}))
    }

    /// `None` is a non-call item. Invalid identity is an error; malformed
    /// function arguments remain a typed call for its owning refusal path.
    pub fn tool_call(&self) -> Result<Option<ToolCall>, &'static str> {
        let Some(kind) = self.0.get("type").and_then(Value::as_str) else {
            return Ok(None);
        };
        if kind != "function_call" && kind != "custom_tool_call" {
            return Ok(None);
        }
        let object = self.0.as_object().ok_or("malformed tool call")?;
        match object.get("namespace") {
            None | Some(Value::Null) => {}
            Some(Value::String(namespace)) if namespace == "functions" => {}
            _ => return Err("unsupported tool namespace"),
        }
        let execution = match object.get("async") {
            None | Some(Value::Bool(false)) => ToolExecution::Synchronous,
            Some(Value::Bool(true)) => ToolExecution::Asynchronous,
            _ => return Err("invalid tool async mode"),
        };
        let call_id = object
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or("missing call_id")?;
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or("missing tool name")?;
        let input = if kind == "custom_tool_call" {
            if matches!(
                object.get("status").and_then(Value::as_str),
                Some("in_progress" | "incomplete")
            ) {
                return Err("unfinished custom tool call");
            }
            ToolInput::Custom(
                object
                    .get("input")
                    .and_then(Value::as_str)
                    .ok_or("invalid custom input")?
                    .to_owned(),
            )
        } else {
            let arguments = object.get("arguments");
            let parsed = match arguments {
                Some(Value::String(text)) => serde_json::from_str::<Value>(text)
                    .map_err(|_| FunctionArgumentError::InvalidJson),
                Some(value) => Ok(value.clone()),
                None => Err(FunctionArgumentError::Missing),
            };
            match parsed.and_then(|value| {
                if value.is_object() {
                    Ok(value)
                } else {
                    Err(FunctionArgumentError::NotObject)
                }
            }) {
                Ok(value) => ToolInput::Function(value),
                Err(reason) => ToolInput::InvalidFunction {
                    arguments: arguments.cloned(),
                    reason,
                },
            }
        };
        Ok(Some(ToolCall {
            call_id: CallId(call_id.to_owned()),
            name: name.to_owned(),
            input,
            execution,
        }))
    }

    /// Settlement provenance is separate from the body and never inferred from it.
    pub fn output_format(&self) -> Result<crate::provider::OutputFormat, serde_json::Error> {
        self.0
            .get("output_format")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map(|format| format.unwrap_or_default())
    }

    pub(crate) fn tool_output_with_format(
        call_id: &CallId,
        kind: ToolKind,
        output: &JobOutput,
        format: crate::provider::OutputFormat,
    ) -> Self {
        let mut item = Self::tool_output(call_id, kind, output);
        if format != crate::provider::OutputFormat::LegacyOpaque {
            item.0["output_format"] =
                serde_json::to_value(format).expect("output format is serializable");
        }
        item
    }

    /// The call kind must come from the persisted invocation, including recovery.
    pub fn tool_output(call_id: &CallId, kind: ToolKind, output: &JobOutput) -> Self {
        let value = match output {
            JobOutput::Completed(Ok(value)) => value.clone(),
            JobOutput::Completed(Err(error)) => error.output_value(),
            JobOutput::Cancelled => json!({ "error": "job cancelled" }),
            JobOutput::CancelledWithReceipt(receipt) => json!({
                "error": "job cancelled",
                "receipt": match receipt {
                    Ok(value) => value.clone(),
                    Err(failure) => failure.output_value(),
                },
            }),
            JobOutput::Interrupted => json!({ "error": "job interrupted" }),
            JobOutput::CancellationUnconfirmed(detail) => {
                let mut value =
                    json!({ "error": "cancellation unconfirmed", "detail": detail.message() });
                if let Some(receipt) = detail.result_receipt() {
                    value["result"] = receipt.clone();
                }
                value
            }
        };
        let text = match (kind, output) {
            (ToolKind::Custom, JobOutput::Completed(Ok(Value::String(text)))) => text.clone(),
            _ => serde_json::to_string(&value).expect("JSON value serialization cannot fail"),
        };
        Self::tool_output_text(call_id, kind, &text)
    }

    pub(crate) fn tool_output_text(call_id: &CallId, kind: ToolKind, text: &str) -> Self {
        let tag = match kind {
            ToolKind::Function => "function_call_output",
            ToolKind::Custom => "custom_tool_call_output",
        };
        Self(json!({"type": tag, "call_id": call_id.0, "output": text}))
    }
}

impl Item {
    /// The final positional setting wins; absence retains the admitted default.
    pub fn effective_effort(items: &[Self], default: Effort) -> Effort {
        items
            .iter()
            .rev()
            .find_map(Self::configuration_effort)
            .unwrap_or(default)
    }

    /// Whether this is a positional reasoning-effort update.
    pub fn is_configuration_update(&self) -> bool {
        self.0.get("type").and_then(Value::as_str) == Some("configuration_update")
    }

    /// Read the effort carried by a well-formed settings item.
    pub fn configuration_effort(&self) -> Option<Effort> {
        if !self.is_configuration_update() {
            return None;
        }
        serde_json::from_value(self.0.get("reasoning")?.get("effort")?.clone()).ok()
    }

    /// Construct the sole settings item supported by the harness.
    pub fn configuration_update(effort: Effort) -> Self {
        Self(json!({
            "type": "configuration_update",
            "reasoning": { "effort": effort }
        }))
    }
}

#[cfg(test)]
mod tool_contract_tests {
    use super::*;

    #[test]
    fn tool_calls_and_outputs_preserve_kind_identity_and_wire_input() {
        let raw = "line 1\n\"quoted\" \\\\ λ";
        let item = Item(json!({"type":"custom_tool_call","call_id":"c","name":"cell","input":raw}));
        let roundtrip: Item = serde_json::from_str(&serde_json::to_string(&item).unwrap()).unwrap();
        let call = roundtrip.tool_call().unwrap().unwrap();
        assert_eq!(call.call_id, CallId("c".into()));
        assert_eq!(call.name, "cell");
        assert_eq!(call.input, ToolInput::Custom(raw.into()));
        let output = Item::tool_output(
            &call.call_id,
            call.input.kind(),
            &JobOutput::Completed(Ok(Value::String(raw.into()))),
        );
        assert_eq!(output.0["type"], "custom_tool_call_output");
        assert_eq!(output.0["call_id"], "c");
        assert_eq!(output.0["output"], raw);

        let arguments = json!({"query": raw});
        let item = Item(
            json!({"type":"function_call","call_id":"f","name":"lookup","arguments":arguments}),
        );
        let roundtrip: Item = serde_json::from_str(&serde_json::to_string(&item).unwrap()).unwrap();
        let call = roundtrip.tool_call().unwrap().unwrap();
        assert_eq!(call.call_id, CallId("f".into()));
        assert_eq!(call.name, "lookup");
        assert_eq!(call.input, ToolInput::Function(arguments.clone()));
        let output = Item::tool_output(
            &call.call_id,
            call.input.kind(),
            &JobOutput::Completed(Ok(arguments.clone())),
        );
        assert_eq!(output.0["type"], "function_call_output");
        assert_eq!(output.0["call_id"], "f");
        assert_eq!(
            serde_json::from_str::<Value>(output.0["output"].as_str().unwrap()).unwrap(),
            arguments
        );
    }

    #[test]
    fn tool_call_parser_distinguishes_non_calls_from_malformed_calls() {
        assert_eq!(
            Item(json!({"type":"custom_tool_call","call_id":"bad","name":"cell","input":{}}))
                .tool_call(),
            Err("invalid custom input")
        );
        assert_eq!(
            Item(json!({"type":"custom_tool_call","call_id":"bad","name":"cell","arguments":{}}))
                .tool_call(),
            Err("invalid custom input"),
        );
        for (arguments, reason) in [
            (None, FunctionArgumentError::Missing),
            (Some(json!("{")), FunctionArgumentError::InvalidJson),
            (Some(json!([1])), FunctionArgumentError::NotObject),
        ] {
            let mut item = json!({"type":"function_call","call_id":"bad","name":"lookup"});
            if let Some(value) = &arguments {
                item["arguments"] = value.clone();
            }
            let call = Item(item).tool_call().unwrap().unwrap();
            assert_eq!(call.call_id.0, "bad");
            assert_eq!(call.input, ToolInput::InvalidFunction { arguments, reason });
        }
        for kind in ["agent_message", "here_fork"] {
            assert_eq!(
                Item(json!({"type":kind,"call_id":"c","name":"cell","input":"decoy"})).tool_call(),
                Ok(None)
            );
        }
    }

    #[test]
    fn tool_kind_uses_wire_stable_names() {
        assert_eq!(
            serde_json::to_string(&ToolKind::Function).unwrap(),
            "\"function\""
        );
        assert_eq!(
            serde_json::to_string(&ToolKind::Custom).unwrap(),
            "\"custom\""
        );
        assert_eq!(
            serde_json::from_str::<ToolKind>("\"custom\"").unwrap(),
            ToolKind::Custom
        );
    }
}
