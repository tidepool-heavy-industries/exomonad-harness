//! Installed wire encodings retain their issuing host contract.
use super::*;
use crate::item::{ToolCall, ToolExecution};
use crate::transport::ToolEncodingProfile;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EncodingMap {
    profile: ToolEncodingProfile,
    rows: BTreeMap<String, Encoding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Encoding {
    Identity,
    NativeText,
    Text { field: String, delivery: bool },
    Arguments,
}

impl EncodingMap {
    pub(crate) fn profile(&self) -> ToolEncodingProfile {
        self.profile
    }
    pub(crate) fn project(
        manifest: &EmbeddedToolManifest,
        profile: ToolEncodingProfile,
    ) -> Result<(EmbeddedToolManifest, Self), EmbeddedError> {
        Self::project_with_native_text(manifest, profile, false)
    }

    pub(super) fn project_with_native_text(
        manifest: &EmbeddedToolManifest,
        profile: ToolEncodingProfile,
        native_text: bool,
    ) -> Result<(EmbeddedToolManifest, Self), EmbeddedError> {
        let mut tools = manifest.tools.to_vec();
        let mut rows = BTreeMap::new();
        for tool in &mut tools {
            let name = tool["name"]
                .as_str()
                .expect("admitted declaration")
                .to_owned();
            if profile == ToolEncodingProfile::Native {
                rows.insert(name, Encoding::Identity);
                continue;
            }
            if name.len() > 128
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            {
                return Err(EmbeddedError::Surface(format!(
                    "unsupported flat tool name {name}"
                )));
            }
            if tool.get("namespace").is_some_and(|value| !value.is_null()) {
                return Err(EmbeddedError::Surface(format!(
                    "tool namespace is not flat: {name}"
                )));
            }
            if profile == ToolEncodingProfile::FunctionResults {
                if manifest.kinds[&name] != ToolKind::Function {
                    return Err(EmbeddedError::Surface(format!(
                        "function-results contract requires a function tool: {name}"
                    )));
                }
                let encoding = if native_text && manifest.native_text_tools.contains(&name) {
                    *tool = json!({"type":"custom", "name":name,
                        "description":tool["description"].as_str().unwrap_or(""),
                        "format":{"type":"text"}});
                    Encoding::NativeText
                } else {
                    Encoding::Identity
                };
                rows.insert(name, encoding);
                continue;
            }
            let delivery = manifest.scheduling.get(&name).copied().unwrap_or_default()
                == ToolScheduling::Async;
            let encoding = if manifest.kinds[&name] == ToolKind::Custom {
                Encoding::Text {
                    field: manifest
                        .text_fields
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| "input".into()),
                    delivery,
                }
            } else if delivery {
                Encoding::Arguments
            } else {
                Encoding::Identity
            };
            if !matches!(encoding, Encoding::Identity) {
                let (field, schema) = match &encoding {
                    Encoding::Text { field, .. } => (field.clone(), json!({"type":"string"})),
                    Encoding::Arguments => ("arguments".into(), tool["parameters"].clone()),
                    Encoding::Identity | Encoding::NativeText => unreachable!(),
                };
                let mut properties = serde_json::Map::new();
                properties.insert(field.clone(), schema);
                let mut required = vec![field];
                if delivery {
                    properties.insert(
                        "delivery".into(),
                        json!({"type":"string","enum":["wait","background"]}),
                    );
                    required.push("delivery".into());
                }
                let description = tool["description"].as_str().unwrap_or("").to_owned();
                *tool = json!({"type":"function","name":name,"description":description,
                    "strict":true,"parameters":{"type":"object","properties":properties,
                    "required":required,"additionalProperties":false}});
            }
            tool.as_object_mut()
                .expect("admitted declaration")
                .remove("async");
            rows.insert(name, encoding);
        }
        let mut projected =
            EmbeddedToolManifest::with_scheduling(tools, manifest.scheduling.clone())?;
        // Async is host policy, not a supported wire declaration extension.
        if profile != ToolEncodingProfile::Native {
            let mut tools = projected.tools.to_vec();
            for tool in &mut tools {
                tool.as_object_mut().expect("admitted").remove("async");
            }
            projected.tools = tools.into();
        }
        if profile == ToolEncodingProfile::FunctionResults {
            projected.omission = manifest.omission.clone();
        }
        Ok((projected, Self { profile, rows }))
    }

    pub(crate) fn decode(
        &self,
        name: &str,
        input: ToolInput,
    ) -> Result<(ToolInput, Option<ToolExecution>), ProviderError> {
        let fail =
            || ProviderError::Tool(format!("invalid installed tool envelope for {name}").into());
        if self.profile == ToolEncodingProfile::FunctionResults {
            if !self.admits_function_result_kind(name, input.kind()) {
                return Err(fail());
            }
            return Ok((input, Some(ToolExecution::Synchronous)));
        }
        let row = self.rows.get(name).ok_or_else(fail)?;
        if matches!(row, Encoding::Identity) {
            return Ok((input, None));
        }
        let ToolInput::Function(Value::Object(mut arguments)) = input else {
            return Err(fail());
        };
        let delivery = match row {
            Encoding::Text { delivery, .. } => *delivery,
            Encoding::Arguments => true,
            _ => unreachable!(),
        };
        let execution = if delivery {
            match arguments
                .remove("delivery")
                .and_then(|v| v.as_str().map(str::to_owned))
                .as_deref()
            {
                Some("wait") => ToolExecution::Synchronous,
                Some("background") => ToolExecution::Asynchronous,
                _ => return Err(fail()),
            }
        } else {
            ToolExecution::Synchronous
        };
        let (field, custom) = match row {
            Encoding::Text { field, .. } => (field.as_str(), true),
            Encoding::Arguments => ("arguments", false),
            _ => unreachable!(),
        };
        let value = arguments.remove(field).ok_or_else(fail)?;
        if !arguments.is_empty() {
            return Err(fail());
        }
        let input = if custom {
            ToolInput::Custom(value.as_str().ok_or_else(fail)?.to_owned())
        } else {
            if !value.is_object() {
                return Err(fail());
            }
            ToolInput::Function(value)
        };
        Ok((input, Some(execution)))
    }

    pub(super) fn admits_function_result_kind(&self, name: &str, kind: ToolKind) -> bool {
        // Identity rows in earlier FunctionResults installations are functions.
        // Unknown function names still reach the actor's ordinary refusal path.
        let native_text = matches!(self.rows.get(name), Some(Encoding::NativeText));
        native_text == (kind == ToolKind::Custom)
    }

    pub(crate) fn execution(&self, call: &ToolCall) -> Result<ToolExecution, ProviderError> {
        if self.profile == ToolEncodingProfile::FunctionResults {
            if !self.admits_function_result_kind(&call.name, call.input.kind()) {
                return Err(ProviderError::Tool(
                    "call does not match issuing tool surface".into(),
                ));
            }
            return Ok(ToolExecution::Synchronous);
        }
        self.decode(&call.name, call.input.clone())
            .map(|(_, execution)| {
                execution.unwrap_or(if self.profile == ToolEncodingProfile::Native {
                    call.execution
                } else {
                    ToolExecution::Synchronous
                })
            })
    }
}

fn operation_policy(
    store: &Store,
    operation: &crate::model::OperationId,
) -> Result<Value, ProviderError> {
    let fail = |s: String| ProviderError::Tool(s.into());
    let mut selected = None;
    for event in store
        .events(Some(&operation.request))
        .map_err(|e| fail(e.to_string()))?
    {
        if event.kind != "tool_scheduling" {
            continue;
        }
        let value: Value = serde_json::from_str(&event.payload).map_err(|e| fail(e.to_string()))?;
        if value.get("operation")
            != Some(&serde_json::to_value(operation).expect("operation serializes"))
        {
            continue;
        }
        if selected.as_ref().is_some_and(|prior| prior != &value) {
            return Err(fail("conflicting issuing operation surfaces".into()));
        }
        selected = Some(value);
    }
    selected.ok_or_else(|| fail("missing issuing operation surface".into()))
}

pub(super) fn operation_surface(
    store: &Store,
    operation: &crate::model::OperationId,
) -> Result<Value, ProviderError> {
    operation_policy(store, operation)?
        .get("surface")
        .cloned()
        .ok_or_else(|| ProviderError::Tool("missing issuing operation surface".into()))
}

pub(crate) fn recorded_execution(
    store: &Store,
    operation: &crate::model::OperationId,
    call: &ToolCall,
    profile: ToolEncodingProfile,
) -> Result<ToolExecution, ProviderError> {
    if profile == ToolEncodingProfile::Native {
        return Ok(call.execution);
    }
    let fail = |s: String| ProviderError::Tool(s.into());
    let surface = operation_surface(store, operation)?;
    let map: EncodingMap = serde_json::from_value(
        surface
            .get("encoding")
            .cloned()
            .ok_or_else(|| fail("missing issuing tool encoding".into()))?,
    )
    .map_err(|e| fail(e.to_string()))?;
    if map.profile != profile {
        return Err(fail("issuing tool encoding profile mismatch".into()));
    }
    let execution = map.execution(call)?;
    let expected = match execution {
        ToolExecution::Synchronous => "wait",
        ToolExecution::Asynchronous => "background",
    };
    if operation_policy(store, operation)?["execution"] != expected {
        return Err(fail("issuing operation delivery mismatch".into()));
    }
    Ok(execution)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CallId;

    fn custom(schedule: ToolScheduling) -> EmbeddedToolManifest {
        EmbeddedToolManifest::with_text_fields(
            vec![json!({"type":"custom","name":"notebook","description":"same host"})],
            HashMap::from([("notebook".into(), schedule)]),
            HashMap::from([("notebook".into(), "source".into())]),
        )
        .unwrap()
    }

    #[test]
    fn native_text_projection_requires_an_opted_in_plain_string_and_the_astra_route() {
        use crate::transport::ResponsesRoute;

        let parameters = json!({"type":"object", "properties":{"source":{"type":"string"}},
            "required":["source"], "additionalProperties":false});
        let schema = harness_schema::FunctionToolSchema::new(parameters.clone()).unwrap();
        let tools = ["cell", "structured"].map(|name| {
            json!({"type":"function", "name":name, "description":"same host",
                "parameters":parameters, "strict":true})
        });
        for (name, field) in [("unknown", "source"), ("cell", "other")] {
            assert!(
                EmbeddedToolManifest::new(tools.to_vec())
                    .unwrap()
                    .with_native_text_fields(HashMap::from([(name.into(), field.into())]))
                    .is_err()
            );
        }
        let manifest = EmbeddedToolManifest::new(tools.to_vec())
            .unwrap()
            .with_function_schemas(&HashMap::from([
                ("cell".into(), schema.clone()),
                ("structured".into(), schema),
            ]))
            .unwrap()
            .with_native_text_fields(HashMap::from([("cell".into(), "source".into())]))
            .unwrap();
        let source = "  λ \"雪\"\n";
        let custom = ToolInput::Custom(source.into());
        let function = ToolInput::Function(json!({"source":source}));
        let profile = ToolEncodingProfile::FunctionResults;
        for (route, model, native) in [
            (ResponsesRoute::ChatGptPlan, "gpt-6.3-astra", true),
            (ResponsesRoute::ChatGptPlan, "another-model", false),
            (ResponsesRoute::DeepSeek, "gpt-6.3-astra", false),
            (ResponsesRoute::GeminiInteractions, "gpt-6.3-astra", false),
        ] {
            let (wire, map) = EncodingMap::project_with_native_text(
                &manifest,
                profile,
                route.supports_function_results_native_text(model),
            )
            .unwrap();
            let retained: EncodingMap = serde_json::from_value(json!(map)).unwrap();
            if native {
                assert_eq!(
                    wire.tools[0],
                    json!({"type":"custom", "name":"cell",
                    "description":"same host", "format":{"type":"text"}})
                );
                assert_eq!(
                    retained.decode("cell", custom.clone()).unwrap(),
                    (custom.clone(), Some(ToolExecution::Synchronous))
                );
                assert!(retained.decode("cell", function.clone()).is_err());
            } else {
                assert_eq!(wire.tools[0], tools[0]);
                assert_eq!(
                    retained.decode("cell", function.clone()).unwrap(),
                    (function.clone(), Some(ToolExecution::Synchronous))
                );
                assert!(retained.decode("cell", custom.clone()).is_err());
            }
            assert_eq!(wire.tools[1], tools[1]);
            assert_eq!(wire.omission, manifest.omission);
            assert!(retained.decode("structured", custom.clone()).is_err());
            assert!(retained.decode("unknown", function.clone()).is_ok());
            assert!(retained.decode("unknown", custom.clone()).is_err());
        }
    }

    #[test]
    fn explicit_delivery_preserves_exact_custom_source_and_native_encoding() {
        let manifest = custom(ToolScheduling::Async);
        let (wire, map) =
            EncodingMap::project(&manifest, ToolEncodingProfile::FunctionOnlyExplicitDelivery)
                .unwrap();
        assert_eq!(wire.tools[0]["type"], "function");
        assert!(wire.tools[0].get("async").is_none());
        let source = "  display (\"雪 \\\"quoted\\\"\")\n-- {source: not JSON}\n";
        for (delivery, execution) in [
            ("wait", ToolExecution::Synchronous),
            ("background", ToolExecution::Asynchronous),
        ] {
            let input = ToolInput::Function(json!({"source":source,"delivery":delivery}));
            let call = ToolCall {
                call_id: CallId("same".into()),
                name: "notebook".into(),
                input: input.clone(),
                execution: ToolExecution::Synchronous,
            };
            assert_eq!(map.execution(&call).unwrap(), execution);
            assert_eq!(
                map.decode("notebook", input).unwrap().0,
                ToolInput::Custom(source.into())
            );
        }
        let (native, native_map) =
            EncodingMap::project(&manifest, ToolEncodingProfile::Native).unwrap();
        assert_eq!(native.tools[0]["type"], "custom");
        assert_eq!(
            native_map
                .decode("notebook", ToolInput::Custom(source.into()))
                .unwrap(),
            (ToolInput::Custom(source.into()), None)
        );
    }

    #[test]
    fn explicit_delivery_rejects_wrong_envelopes_and_reserved_text_field() {
        let (_, map) = EncodingMap::project(
            &custom(ToolScheduling::Async),
            ToolEncodingProfile::FunctionOnlyExplicitDelivery,
        )
        .unwrap();
        for value in [
            json!({"source":"x"}),
            json!({"source":0,"delivery":"wait"}),
            json!({"source":"x","delivery":"later"}),
            json!({"source":"x","delivery":"wait","extra":true}),
        ] {
            assert!(map.decode("notebook", ToolInput::Function(value)).is_err());
        }
        assert!(
            map.decode("notebook", ToolInput::Custom("raw".into()))
                .is_err()
        );
        assert!(
            map.decode("unknown", ToolInput::Function(json!({})))
                .is_err()
        );
        assert!(
            EmbeddedToolManifest::with_text_fields(
                vec![json!({"type":"custom","name":"x"})],
                HashMap::new(),
                HashMap::from([("x".into(), "delivery".into())])
            )
            .is_err()
        );
        let (_, sync) = EncodingMap::project(
            &custom(ToolScheduling::BeforeNextInference),
            ToolEncodingProfile::FunctionOnlyExplicitDelivery,
        )
        .unwrap();
        assert!(
            sync.decode(
                "notebook",
                ToolInput::Function(json!({"source":"x","delivery":"background"}))
            )
            .is_err()
        );
    }

    #[test]
    fn structured_envelope_does_not_steal_original_delivery_fields() {
        let tools = vec![
            json!({"type":"function","name":"structured","strict":true,"parameters":{"type":"object","properties":{"delivery":{"type":"string"}},"required":["delivery"],"additionalProperties":false}}),
        ];
        let original = json!({"delivery":"a domain value"});
        let async_manifest = EmbeddedToolManifest::with_scheduling(
            tools.clone(),
            HashMap::from([("structured".into(), ToolScheduling::Async)]),
        )
        .unwrap();
        let (_, map) = EncodingMap::project(
            &async_manifest,
            ToolEncodingProfile::FunctionOnlyExplicitDelivery,
        )
        .unwrap();
        assert_eq!(
            map.decode(
                "structured",
                ToolInput::Function(json!({"arguments":original,"delivery":"background"}))
            )
            .unwrap(),
            (
                ToolInput::Function(original.clone()),
                Some(ToolExecution::Asynchronous)
            )
        );
        let sync_manifest = EmbeddedToolManifest::with_scheduling(
            tools,
            HashMap::from([("structured".into(), ToolScheduling::BeforeNextInference)]),
        )
        .unwrap();
        let (_, map) = EncodingMap::project(
            &sync_manifest,
            ToolEncodingProfile::FunctionOnlyExplicitDelivery,
        )
        .unwrap();
        assert_eq!(
            map.decode("structured", ToolInput::Function(original.clone()))
                .unwrap(),
            (ToolInput::Function(original), None)
        );
    }
    #[test]
    fn function_results_preserves_domain_arguments_and_start_scheduling() {
        let manifest = EmbeddedToolManifest::with_scheduling(
            vec![json!({"type":"function","name":"work","strict":true,"parameters":{"type":"object","properties":{"delivery":{"type":"string"}},"required":["delivery"],"additionalProperties":false}})],
            HashMap::from([("work".into(), ToolScheduling::Async)]),
        ).unwrap();
        let (projected, map) =
            EncodingMap::project(&manifest, ToolEncodingProfile::FunctionResults).unwrap();
        assert_eq!(projected.scheduling["work"], ToolScheduling::Async);
        assert!(projected.tools[0].get("async").is_none());
        assert_eq!(
            projected.tools[0]["parameters"],
            manifest.tools[0]["parameters"]
        );
        let input = ToolInput::Function(json!({"delivery":"domain value"}));
        assert_eq!(
            map.decode("work", input.clone()).unwrap(),
            (input, Some(ToolExecution::Synchronous))
        );
        assert!(
            EncodingMap::project(
                &custom(ToolScheduling::Async),
                ToolEncodingProfile::FunctionResults
            )
            .is_err()
        );
    }
}
