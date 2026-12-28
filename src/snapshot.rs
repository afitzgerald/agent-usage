use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize, Serializer};

pub const USAGE_SCHEMA: u32 = 3;
pub const MODELS_SCHEMA: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct Timestamp(pub DateTime<Utc>);

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_rfc3339_opts(SecondsFormat::Secs, true))
    }
}

pub fn parse_reset(raw: &str) -> Option<Timestamp> {
    let date = DateTime::parse_from_rfc3339(raw).ok()?;
    DateTime::from_timestamp(date.timestamp(), 0).map(Timestamp)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub schema: u32,
    pub generated_at: Timestamp,
    pub agents: Vec<AgentUsage>,
}

#[derive(Deserialize, Serialize)]
pub struct AgentUsage {
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<Quota>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalog {
    pub schema: u32,
    pub generated_at: Timestamp,
    pub agents: Vec<AgentModels>,
}

#[derive(Deserialize, PartialEq, Serialize)]
pub struct AgentModels {
    pub agent: String,
    pub models: Vec<AvailableModel>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableModel {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_levels: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Idle,
    Ok,
    SignedOut,
    Failed,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Quota {
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
    pub windows: Vec<QuotaWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spend: Option<Spend>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_resets: Option<LimitResets>,
}

impl Quota {
    pub fn empty(status: Status) -> Self {
        Self {
            status,
            updated_at: None,
            windows: vec![],
            spend: None,
            limit_resets: None,
        }
    }

    pub fn failed(previous: Option<&Self>) -> Self {
        let mut quota = previous
            .cloned()
            .unwrap_or_else(|| Self::empty(Status::Failed));
        quota.status = Status::Failed;
        quota
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub percent_used: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Spend {
    pub used: Amount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Amount {
    #[serde(alias = "amount_minor")]
    pub amount_minor: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    pub exponent: i64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitResets {
    pub available_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redeemable_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grants: Option<Vec<Grant>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<Timestamp>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub name: String,
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_redeemable: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub updated_at: Timestamp,
    pub window_days: i32,
    pub days: Vec<Day>,
    pub models: Vec<ModelUsage>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    pub requests: i64,
}

impl Counts {
    pub fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.requests = self.requests.saturating_add(other.requests);
    }

    pub fn input_output(self) -> i64 {
        self.input.saturating_add(self.output)
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Day {
    pub day: String,
    pub usage: Counts,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ModelUsage {
    pub model: String,
    pub usage: Counts,
}
