use std::collections::BTreeMap;

use meilisearch_types::zerodb_typed::types::{SerdeJson, Str};
use meilisearch_types::zerodb_typed::RwTxn;
use serde::{Deserialize, Serialize};

use crate::Result;

/// Database const names for the `FeatureData`.
mod db_name {
    pub const EXPERIMENTAL_FEATURES: &str = "experimental-features";
}

mod db_keys {
    pub const NETWORK: &str = "network";
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Network {
    #[serde(default, rename = "self")]
    pub local: Option<String>,
    #[serde(default)]
    pub remotes: BTreeMap<String, Remote>,
    #[serde(default)]
    pub sharding: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Remote {
    pub url: String,
    #[serde(default)]
    pub search_api_key: Option<String>,
    #[serde(default)]
    pub write_api_key: Option<String>,
}

pub fn get_network(
    dbo: &meilisearch_types::zerodb_typed::Env,
    wtxn: &RwTxn,
) -> Result<Option<Network>> {
    let Some(network_db) =
        meilisearch_types::zerodb_typed::Database::<Str, SerdeJson<Network>>::open(
            dbo,
            wtxn,
            Some(db_name::EXPERIMENTAL_FEATURES),
        )?
    else {
        return Ok(None);
    };

    Ok(network_db.get(wtxn, db_keys::NETWORK)?)
}
