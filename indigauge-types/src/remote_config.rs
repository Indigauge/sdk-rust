use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentAssignment {
  pub experiment_id: String,
  pub variant: ExperimentVariant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExperimentVariant {
  Control,
  Treatment,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConfigResolution {
  pub revision: u64,
  pub values: BTreeMap<String, Value>,
  pub assignments: Vec<ExperimentAssignment>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentExposure {
  pub experiment_id: String,
  pub variant: ExperimentVariant,
  pub revision: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExperimentExposureResponse {
  pub recorded: bool,
}
