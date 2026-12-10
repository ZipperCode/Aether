use crate::error::McpError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub data: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(data: Value) -> Self {
        Self {
            data,
            summary: None,
            is_error: false,
        }
    }

    pub fn ok_with_summary(summary: impl Into<String>, data: Value) -> Self {
        Self {
            data,
            summary: Some(summary.into()),
            is_error: false,
        }
    }

    pub fn from_serializable<T: Serialize>(value: &T) -> Result<Self, McpError> {
        Ok(Self::ok(serde_json::to_value(value)?))
    }

    pub fn error(message: impl Into<String>, details: Option<Value>) -> Self {
        let msg = message.into();
        let data = match details {
            Some(extra) => json!({ "error": msg, "details": extra }),
            None => json!({ "error": msg }),
        };
        Self {
            data,
            summary: None,
            is_error: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedAction {
    pub action: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(default)]
    pub reversible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DryRunPlan {
    pub dry_run: bool,
    pub summary: String,
    pub actions: Vec<PlannedAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl DryRunPlan {
    pub fn new(summary: impl Into<String>, actions: Vec<PlannedAction>) -> Self {
        Self {
            dry_run: true,
            summary: summary.into(),
            actions,
            warnings: Vec::new(),
        }
    }

    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepReport {
    pub step: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

impl StepReport {
    pub fn ok(step: impl Into<String>, detail: Option<String>, data: Option<Value>) -> Self {
        Self {
            step: step.into(),
            status: "ok".to_string(),
            detail,
            data,
            elapsed_ms: None,
        }
    }

    pub fn skipped(step: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            step: step.into(),
            status: "skipped".to_string(),
            detail: Some(detail.into()),
            data: None,
            elapsed_ms: None,
        }
    }

    pub fn failed(step: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            step: step.into(),
            status: "failed".to_string(),
            detail: Some(detail.into()),
            data: None,
            elapsed_ms: None,
        }
    }

    pub fn with_elapsed_ms(mut self, elapsed_ms: u64) -> Self {
        self.elapsed_ms = Some(elapsed_ms);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyEvidence {
    pub verified: bool,
    pub check: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<Value>,
}
