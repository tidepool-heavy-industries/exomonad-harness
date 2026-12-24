//! Typed inference hooks. Transport attempts and completed turns have different lifetimes.
use crate::{item::Item, model::Effort};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Engine's next action for this run, independent of any subsequent mailbox wake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnDisposition {
    Continue,
    Finish,
}

/// One live response at its synchronous settlement boundary. This request
/// identifies the original model response even if a tool changed the head.
/// Items are the response itself. Tool outputs belong to each exact operation.
#[derive(Clone, Copy, Debug)]
pub struct CompletedTurn<'a> {
    pub origin: &'a crate::model::ConversationIdentity,
    pub request: &'a crate::model::RequestId,
    pub items: &'a [Item],
    pub disposition: TurnDisposition,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestPlan {
    pub items: Vec<Item>,
    pub tools_allowed: Vec<Value>,
    pub effort: Effort,
}

impl RequestPlan {
    pub fn as_view(&self) -> RequestPlanView<'_> {
        RequestPlanView {
            items: &self.items,
            tools_allowed: &self.tools_allowed,
            effort: self.effort,
        }
    }
}

/// A hook observes the existing input and manifest without copying either.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct RequestPlanView<'a> {
    pub items: &'a [Item],
    pub tools_allowed: &'a [Value],
    pub effort: Effort,
}

impl RequestPlanView<'_> {
    pub fn to_owned(&self) -> RequestPlan {
        RequestPlan {
            items: self.items.to_vec(),
            tools_allowed: self.tools_allowed.to_vec(),
            effort: self.effort,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum BeforeRequestDecision {
    #[default]
    Send,
    /// Select names from the final advertised tool list for this attempt.
    SendRestricted { tools_allowed: Vec<String> },
    /// Append one provider-authored user context message to this attempt only.
    /// `None` retains automatic tool choice; `Some` selects final advertised names.
    Inject {
        item: Item,
        tools_allowed: Option<Vec<String>>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BeforeRequestResult {
    pub decision: BeforeRequestDecision,
    /// Provider-opaque; the harness persists but never interprets this value.
    pub evidence: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn send_plan_and_opaque_evidence_cross_serde_boundary() {
        let plan = RequestPlan {
            items: vec![Item(json!({"type":"message","content":"hello"}))],
            tools_allowed: vec![json!({"type":"function","name":"echo"})],
            effort: Effort::Medium,
        };
        let encoded = serde_json::to_value(&plan).unwrap();
        assert_eq!(
            serde_json::from_value::<RequestPlan>(encoded).unwrap(),
            plan
        );
        let result = BeforeRequestResult {
            decision: BeforeRequestDecision::Send,
            evidence: Some(json!({"source":"deterministic-hook"})),
        };
        assert_eq!(
            serde_json::from_value::<BeforeRequestResult>(serde_json::to_value(&result).unwrap())
                .unwrap(),
            result
        );
    }

    #[test]
    fn restricted_names_and_evidence_cross_serde_boundary() {
        let result = BeforeRequestResult {
            decision: BeforeRequestDecision::SendRestricted {
                tools_allowed: vec!["echo".into()],
            },
            evidence: Some(json!({"opaque": [1, 2]})),
        };
        let encoded = serde_json::to_value(&result).unwrap();
        assert_eq!(
            serde_json::from_value::<BeforeRequestResult>(encoded).unwrap(),
            result
        );
    }

    #[test]
    fn injected_context_and_restriction_cross_serde_boundary() {
        let result = BeforeRequestResult {
            decision: BeforeRequestDecision::Inject {
                item: Item(json!({"type":"message","role":"user","content":"context"})),
                tools_allowed: Some(vec!["sleep".into()]),
            },
            evidence: Some(json!({"source":"deterministic-browser"})),
        };
        let encoded = serde_json::to_value(&result).unwrap();
        assert_eq!(
            serde_json::from_value::<BeforeRequestResult>(encoded).unwrap(),
            result
        );
    }
}
