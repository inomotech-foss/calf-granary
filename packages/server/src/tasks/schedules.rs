//! How often the worker schedules each task kind.

use core::time::Duration;

use calf_granary_server_db::queries::task::set_schedule_period;
use deadpool_postgres::Client;
use serde::Deserialize;

use super::TaskKind;
use crate::duration::ConfigDuration;

/// The periods of the task kinds. Kinds without one keep their period.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Schedules {
    /// How often stores are checked against their maximum size, 10 minutes
    /// by default.
    evict: Option<ConfigDuration>,
    /// How often entries expire and unreferenced objects are swept, 24 hours
    /// by default. Each run lists every store.
    prune: Option<ConfigDuration>,
    /// How often chunks move to the store of their longest-lived cache, 24
    /// hours by default.
    tier: Option<ConfigDuration>,
}

impl Schedules {
    /// Writes the configured periods to the schedule.
    ///
    /// A shorter period takes effect right away.
    pub(crate) async fn apply(&self, client: &Client) -> Result<(), tokio_postgres::Error> {
        for (kind, period) in self.periods() {
            set_schedule_period()
                .bind(client, &period.as_secs_f64(), &kind.name())
                .await?;
            tracing::info!(
                kind = kind.name(),
                seconds = period.as_secs(),
                "set the task period"
            );
        }
        Ok(())
    }

    /// The configured periods.
    fn periods(&self) -> impl Iterator<Item = (TaskKind, Duration)> {
        [
            (TaskKind::Evict, self.evict),
            (TaskKind::Prune, self.prune),
            (TaskKind::Tier, self.tier),
        ]
        .into_iter()
        .filter_map(|(kind, period)| Some((kind, period?.into())))
    }

    /// Whether every configured period is longer than zero.
    pub(crate) fn is_valid(&self) -> bool {
        self.periods().all(|(_, period)| !period.is_zero())
    }
}
