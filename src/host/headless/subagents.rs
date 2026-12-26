use omp_rpc::{Command, GetSubagentsCommand};

use super::Inner;
use crate::proto::WorkSubagent;

impl Inner {
    pub(super) async fn read_subagents(&self) -> Result<Vec<WorkSubagent>, String> {
        let reply = self
            .rpc
            .call(GetSubagentsCommand {}, super::RESPONSE_TIMEOUT)
            .await
            .map_err(|error| format!("get_subagents: {error}"))?;
        if !reply.success {
            return Err(reply
                .error
                .unwrap_or_else(|| "OMP refused get_subagents".into()));
        }
        let roster = GetSubagentsCommand::decode(reply.data)
            .map_err(|error| format!("OMP returned an invalid subagent roster: {error}"))?;
        Ok(roster
            .into_iter()
            .map(|row| WorkSubagent {
                id: row.id,
                agent: row.agent,
                status: row.status.as_str().into(),
            })
            .collect())
    }
}
