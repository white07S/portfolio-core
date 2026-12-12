//! Local sources keep their own bounded queues. The merge never reads ahead.
#![cfg_attr(not(test), allow(dead_code, reason = "assembled during supervised startup"))]

use closes_file::{ClosesFault, ClosesSettings, ClosesSource};
use connector_client::{
    DataClient, DataClientSettings, DataFault, DataSources, LivenessClient, Position, SessionSettings,
};
use controls_engine::{BarFieldSetting, DetectorSettings};
use data_engine::DataConfig;
use node::{Node, ProductionChain};
use tokio::task::JoinSet;

use crate::runner::SharedClock;

pub(crate) struct Inputs {
    pub(crate) bars: DataClient,
    pub(crate) closes: Option<ClosesSource>,
    pub(crate) session: LivenessClient,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("closes requires a matching controls.detectors.price_comparison for each instrument")]
    Comparison,
    #[error(transparent)]
    Bars(#[from] connector_client::StartError),
    #[error(transparent)]
    Closes(#[from] closes_file::StartError),
    #[error(transparent)]
    Session(#[from] connector_client::LivenessStartError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    Bars(DataFault),
    Closes(ClosesFault),
}

/// Borrow the validated sections together with the active calendar and definitions.
pub(crate) struct Settings<'a> {
    pub(crate) data: &'a DataConfig,
    pub(crate) client: &'a DataClientSettings,
    pub(crate) closes: Option<&'a ClosesSettings>,
    pub(crate) detectors: &'a [DetectorSettings],
    pub(crate) session: &'a SessionSettings,
    pub(crate) session_peer_uid: Option<u32>,
}

impl Settings<'_> {
    // Config binds every bar stream to either the connector or the file.
    // Controls validates detectors but cannot check these stream bindings.
    fn check_comparisons(&self) -> Result<(), Error> {
        let Some(closes) = self.closes else {
            return Ok(());
        };
        let streams = &self.data.settings.streams;
        for file in streams.iter().filter(|s| s.source == closes.source_tag) {
            let matched = self.detectors.iter().any(|detector| {
                let Some(pair) = &detector.price_comparison else {
                    return false;
                };
                detector.implementation == controls_engine::CROSS_SOURCE
                    && matches!(pair.field, BarFieldSetting::Close)
                    && pair.instrument == file.instrument.as_str()
                    && Some(pair.bar_interval) == file.bar_interval
                    && pair.sources.contains(&file.source)
                    && streams.iter().any(|other| {
                        other.source != file.source
                            && pair.sources.contains(&other.source)
                            && other.instrument == file.instrument
                            && other.bar_interval == file.bar_interval
                            && other.bar_schedule == file.bar_schedule
                            && other.bar_price_step == file.bar_price_step
                    })
            });
            if !matched {
                return Err(Error::Comparison);
            }
        }
        Ok(())
    }
}

/// Attach before Start. Only the runner consumes arrivals. Keep the drains
/// separately supervised so a full fault queue cannot stall a waiting runner.
/// The reporter must be nonblocking. A drain completes when its source closes.
pub(crate) fn start(
    settings: Settings<'_>,
    node: &Node<ProductionChain>,
    clock: &SharedClock,
    report: impl Fn(Fault) + Clone + Send + 'static,
) -> Result<(Inputs, JoinSet<()>), Error> {
    settings.check_comparisons()?;
    let session = match settings.session_peer_uid {
        Some(uid) => LivenessClient::start_with_peer_uid(settings.session, uid),
        None => LivenessClient::start(settings.session),
    }?;
    let (bars, mut faults, closes) = node.read(|state| {
        let data = state.get().views().data;
        let data = data.get();
        let positions: Vec<_> = data
            .streams()
            .map(|stream| Position {
                stream: stream.key,
                generation: stream.entry.generation,
                sequence: stream.entry.sequence,
                last_close: stream.entry.latest.map(|obs| obs.value.header().event_time),
            })
            .collect();
        let (bars, faults) = DataClient::start(
            settings.client,
            DataSources {
                revisions: &settings.data.revisions,
                calendar: &settings.data.calendar,
                clock: clock.0.clone(),
                positions: &positions,
            },
        )?;
        let closes = settings
            .closes
            .map(|s| ClosesSource::start(s, data, clock.0.clone()))
            .transpose()?;
        Ok::<_, Error>((bars, faults, closes))
    })?;
    let mut drains = JoinSet::new();
    let closes = closes.map(|(source, mut faults)| {
        let report = report.clone();
        drains.spawn(async move {
            while let Some(fault) = faults.recv().await {
                report(Fault::Closes(fault));
            }
        });
        source
    });
    drains.spawn(async move {
        while let Some(fault) = faults.recv().await {
            report(Fault::Bars(fault));
        }
    });
    Ok((
        Inputs {
            bars,
            closes,
            session,
        },
        drains,
    ))
}

#[cfg(test)]
mod tests;
