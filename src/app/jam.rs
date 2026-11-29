use super::*;
use crate::jam::{Failure, Operation};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct JamPanel {
    target: Option<(String, String)>,
    generation: u64,
    pub(crate) pending: Option<Operation>,
    pub(crate) result: Option<Result<Option<crate::jam::Session>, Failure>>,
    updated: Option<Instant>,
    pub(crate) copied: Option<Instant>,
    opened: bool,
    #[cfg(any(test, feature = "demo"))]
    pub(crate) demo_active: Option<bool>,
}

impl JamPanel {
    pub(super) fn reset(&mut self) {
        self.generation += 1;
        self.target = None;
        self.pending = None;
        self.result = None;
        self.updated = None;
        self.copied = None;
        self.opened = false;
    }

    pub(crate) fn cooling_down(&self) -> bool {
        matches!((&self.result,self.updated), (Some(Err(Failure::RateLimited(wait))),Some(at)) if at.elapsed() < *wait)
    }
}

impl App {
    pub(crate) fn jam_device(&self) -> Option<&str> {
        let id = self.soloist_device_id.as_deref()?;
        if !self.is_connected() || !self.targets_own_soloist() {
            return None;
        }
        // Selection can be optimistic. Require a recent positive observation.
        let remote = self.remote_fresh().filter(|r| {
            self.devices_confirmed_at
                .is_none_or(|at| r.received_at >= at)
        });
        let active = match remote {
            Some(r) => r
                .state
                .device
                .as_ref()
                .is_some_and(|d| d.id.as_deref() == Some(id) && d.is_active),
            None => {
                self.devices_confirmed_at
                    .is_some_and(|at| at.elapsed() < DEVICES_FRESH * 3)
                    && self
                        .devices
                        .iter()
                        .any(|d| d.id.as_deref() == Some(id) && d.is_active)
            }
        };
        active.then_some(id)
    }

    fn sync_jam_target(&mut self) {
        let target = self.user_id().zip(self.jam_device()).filter(|_| {
            self.local_ready && matches!(self.local_playback, LocalPlayback::Ready { .. })
        });
        if self
            .jam
            .target
            .as_ref()
            .map(|(a, d)| (a.as_str(), d.as_str()))
            != target
        {
            let target = target.map(|(a, d)| (a.to_owned(), d.to_owned()));
            self.jam.reset();
            self.jam.target = target;
        }
    }

    pub(super) fn update_jam(&mut self, visible: bool) {
        let visible = visible && self.show_devices;
        if !visible && self.jam.pending.is_none() {
            self.jam.opened = false;
            return;
        }
        self.sync_jam_target();
        let opened = visible && !self.jam.opened;
        self.jam.opened = visible;
        if !visible {
            return;
        }
        let refresh = matches!(&self.jam.result, Some(Ok(Some(_))))
            && self
                .jam
                .updated
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(15));
        if opened || self.jam.result.is_none() || refresh {
            self.request_jam(Operation::Read);
        }
    }

    pub(super) fn request_jam(&mut self, op: Operation) {
        self.sync_jam_target();
        let Some((account, device)) = &self.jam.target else {
            return;
        };
        if !self.show_devices
            || self.jam.pending.is_some()
            || self.jam.cooling_down()
            || (op == Operation::Start && !matches!(self.jam.result, Some(Ok(None))))
        {
            return;
        }
        self.jam.generation += 1;
        self.jam.pending = Some(op);
        #[cfg(any(test, feature = "demo"))]
        if let Some(active) = &mut self.jam.demo_active {
            *active |= op == Operation::Start;
            let result = (*active).then(crate::jam::demo_session);
            self.receive_jam(self.jam.generation, Ok(result));
            return;
        }
        self.backend.send(Command::Jam {
            account: account.clone(),
            device: device.clone(),
            generation: self.jam.generation,
            operation: op,
        });
    }

    pub(super) fn receive_jam(
        &mut self,
        generation: u64,
        result: Result<Option<crate::jam::Session>, Failure>,
    ) {
        self.sync_jam_target();
        if generation == self.jam.generation && self.jam.pending.take().is_some() {
            self.jam.result = Some(result);
            self.jam.updated = Some(Instant::now());
        }
    }

    pub(super) fn copy_jam(&mut self, ctx: &egui::Context) {
        self.sync_jam_target();
        if self.show_devices
            && self.jam.pending.is_none()
            && let Some(Ok(Some(session))) = &self.jam.result
            && let Some(url) = &session.invitation
        {
            ctx.copy_text(url.clone());
            self.jam.copied = Some(Instant::now());
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> App {
        let mut app = super::super::tests::test_app(name);
        crate::demo::populate(&mut app);
        app.show_devices = true;
        app.soloist_device_id = app
            .remote
            .as_ref()
            .unwrap()
            .state
            .device
            .as_ref()
            .unwrap()
            .id
            .clone();
        app.selected_device = app.soloist_device_id.clone();
        app
    }

    #[test]
    fn jam_start_requires_absence_and_reopening_keeps_one_operation() {
        let mut app = fixture("jam-lifecycle");
        app.update_jam(true);
        assert!(app.jam.pending == Some(Operation::Read));
        let first = app.jam.generation;
        app.request_jam(Operation::Start);
        assert_eq!(app.jam.generation, first);
        app.receive_jam(first, Ok(None));
        app.request_jam(Operation::Start);
        let start = app.jam.generation;
        assert!(app.jam.pending == Some(Operation::Start));
        app.request_jam(Operation::Start);
        app.show_devices = false;
        app.update_jam(true);
        app.show_devices = true;
        app.update_jam(true);
        assert_eq!(app.jam.generation, start);
        app.receive_jam(start, Err(Failure::Unconfirmed));
        app.request_jam(Operation::Start);
        assert!(app.jam.pending.is_none());
        app.request_jam(Operation::Read);
        app.receive_jam(app.jam.generation, Ok(Some(crate::jam::demo_session())));
        let active = app.jam.generation;
        app.request_jam(Operation::Start);
        assert_eq!(app.jam.generation, active);
        app.show_devices = false;
        app.jam.updated = Some(Instant::now() - Duration::from_secs(60));
        app.update_jam(true);
        assert!(app.jam.pending.is_none());
        app.show_devices = true;
        app.update_jam(false);
        assert!(app.jam.pending.is_none());
        app.update_jam(true);
        assert!(app.jam.pending == Some(Operation::Read));
        app.receive_jam(app.jam.generation, Ok(None));
        assert!(matches!(app.jam.result, Some(Ok(None))));
        app.backend.shutdown();
    }

    #[test]
    fn jam_stale_device_account_access_and_cooldown() {
        let mut app = fixture("jam-stale");
        app.update_jam(true);
        let first = app.jam.generation;
        app.selected_device = Some("phone".into());
        app.receive_jam(first, Ok(Some(crate::jam::demo_session())));
        assert!(app.jam.target.is_none() && app.jam.result.is_none());
        app.selected_device = app.soloist_device_id.clone();
        app.update_jam(true);
        let next = app.jam.generation;
        app.user.as_mut().unwrap().id = "someone-else".into();
        app.receive_jam(next, Ok(Some(crate::jam::demo_session())));
        assert!(app.jam.result.is_none());
        app.update_jam(true);
        let request = app.jam.generation;
        app.receive_jam(request, Err(Failure::RateLimited(Duration::from_secs(30))));
        app.request_jam(Operation::Read);
        assert_eq!(app.jam.generation, request);
        app.local_ready = false;
        app.update_jam(true);
        assert!(app.jam.target.is_none() && app.jam.result.is_none());
        app.backend.shutdown();
    }
}
