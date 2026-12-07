use serde::{Deserialize, Serialize};

/// Deployment accounting. Prices are USD per million tokens, keyed by the exact wire model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelSpendConfig {
    pub daily_microusd: Option<u64>,
    pub per_session_microusd: Option<u64>,
    #[serde(default)]
    pub model_pricing: std::collections::HashMap<String, ConfiguredModelPrice>,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfiguredModelPrice {
    pub input_per_million: Option<f64>,
    pub output_per_million: Option<f64>,
}

impl ConfiguredModelPrice {
    pub fn rates(&self) -> Option<octos_llm::pricing::ModelPricing> {
        Some(octos_llm::pricing::ModelPricing {
            input_per_million: self.input_per_million?,
            output_per_million: self.output_per_million?,
        })
    }
}

impl ModelSpendConfig {
    pub fn capped(&self) -> bool {
        self.daily_microusd.is_some() || self.per_session_microusd.is_some()
    }
}
