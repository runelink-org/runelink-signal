//! Changing groups with signal-cli.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Client, Result};
use crate::signal::Aci;

/// Shorter than home hosts wait for an answer.
const TIMEOUT: Duration = Duration::from_secs(25);

/// Changes to a group, of which signal-cli only makes those that are there.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub member: Vec<Aci>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remove_member: Vec<Aci>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub admin: Vec<Aci>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remove_admin: Vec<Aci>,
}

impl Client {
    /// Create a group, returning its ID.
    pub async fn create_group(
        &self,
        aci: Aci,
        title: &str,
        members: &[Aci],
    ) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Created {
            group_id: String,
        }
        let params = json!({
            "account": aci,
            "name": title,
            "member": members,
        });
        let created =
            self.call::<Created>("updateGroup", params, TIMEOUT).await?;
        Ok(created.group_id)
    }

    pub async fn update_group(
        &self,
        aci: Aci,
        id: &str,
        update: GroupUpdate,
    ) -> Result<()> {
        let mut params = json!(update);
        params["account"] = json!(aci);
        params["groupId"] = json!(id);
        self.call::<Value>("updateGroup", params, TIMEOUT)
            .await
            .map(|_| ())
    }

    pub async fn quit_group(&self, aci: Aci, id: &str) -> Result<()> {
        let params = json!({ "account": aci, "groupId": id });
        self.call::<Value>("quitGroup", params, TIMEOUT)
            .await
            .map(|_| ())
    }
}
