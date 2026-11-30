//! Bind the native queue prefix to the local occurrences it could describe.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use librespot_playback::player::PlayerEvent;
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Clone, Debug)]
pub(super) struct LocalRow {
    pub(super) uri: Arc<str>,
    pub(super) id: u64,
}

impl LocalRow {
    fn new(uri: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            uri: uri.into(),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Default, Debug)]
pub(super) struct QueueView {
    pub(super) generation: u64,
    pub(super) rows: Vec<LocalRow>,
}

struct Inbox {
    events: UnboundedReceiver<PlayerEvent>,
    received: u64,
    live: Arc<QueueView>,
    /// Each view applies up to and including its last already-published event.
    pending: VecDeque<(u64, Arc<QueueView>)>,
}

/// The queue editor and player-event reader share a short, synchronous edit
/// boundary. It includes events already enqueued by the native player, even
/// when the async reader has not yet run.
#[derive(Clone, Default)]
pub struct LocalQueueRows(Option<Arc<Mutex<Inbox>>>);

impl std::fmt::Debug for LocalQueueRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalQueueRows").finish_non_exhaustive()
    }
}

impl PartialEq for LocalQueueRows {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl LocalQueueRows {
    pub(super) fn new(events: UnboundedReceiver<PlayerEvent>) -> Self {
        Self(Some(Arc::new(Mutex::new(Inbox {
            events,
            received: 0,
            live: Arc::default(),
            pending: VecDeque::new(),
        }))))
    }

    pub(super) async fn next(&self) -> Option<(PlayerEvent, Arc<QueueView>)> {
        let inbox = self.0.as_ref()?;
        std::future::poll_fn(|cx| {
            let mut inbox = inbox.lock().unwrap_or_else(|p| p.into_inner());
            inbox.events.poll_recv(cx).map(|event| {
                event.map(|event| {
                    inbox.received += 1;
                    let rows = if let Some((last, rows)) = inbox.pending.front() {
                        let rows = Arc::clone(rows);
                        if *last == inbox.received {
                            inbox.pending.pop_front();
                        }
                        rows
                    } else {
                        Arc::clone(&inbox.live)
                    };
                    (event, rows)
                })
            })
        })
        .await
    }

    fn edit(&self, change: impl FnOnce(&mut QueueView)) {
        let Some(inbox) = &self.0 else { return };
        let mut inbox = inbox.lock().unwrap_or_else(|p| p.into_inner());
        let end = inbox.received + inbox.events.len() as u64;
        if end > inbox.received && inbox.pending.back().is_none_or(|(last, _)| *last < end) {
            let old = Arc::clone(&inbox.live);
            inbox.pending.push_back((end, old));
        }
        change(Arc::make_mut(&mut inbox.live));
    }

    pub(crate) fn initialize(&self, uris: &[String]) {
        let Some(inbox) = &self.0 else { return };
        if inbox
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live
            .rows
            .iter()
            .map(|row| row.uri.as_ref())
            .eq(uris.iter().map(String::as_str))
        {
            return;
        }
        self.edit(|view| view.rows = uris.iter().map(|uri| LocalRow::new(uri)).collect());
    }

    pub(crate) fn rewrite(&self, uris: &[String]) {
        self.edit(|view| {
            view.generation += 1;
            view.rows = uris.iter().map(|uri| LocalRow::new(uri)).collect();
        });
    }

    pub(crate) fn push(&self, uri: &str) {
        self.edit(|view| view.rows.push(LocalRow::new(uri)));
    }

    pub(crate) fn remove(&self, index: usize, uri: &str) {
        self.edit(|view| {
            if view
                .rows
                .get(index)
                .is_some_and(|row| row.uri.as_ref() == uri)
            {
                view.rows.remove(index);
            }
        });
    }

    pub(crate) fn index(&self, id: u64, uri: &str) -> Option<usize> {
        self.0
            .as_ref()?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .live
            .rows
            .iter()
            .position(|row| row.id == id && row.uri.as_ref() == uri)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librespot_playback::player::QueueTrack;

    #[tokio::test]
    async fn unread_native_reports_keep_the_row_ids_from_before_each_edit() {
        let (send, rx) = tokio::sync::mpsc::unbounded_channel();
        let rows = LocalQueueRows::new(rx);
        let report = || PlayerEvent::SetQueue {
            context_uri: String::new(),
            current_track: None,
            next_tracks: vec![QueueTrack {
                uri: "X".into(),
                provider: "queue".into(),
            }],
            prev_tracks: vec![],
        };
        rows.push("X");
        send.send(report()).unwrap();
        rows.rewrite(&[]);
        rows.push("X");
        send.send(report()).unwrap();
        rows.rewrite(&[]);
        rows.push("X");
        send.send(report()).unwrap();
        drop(send);
        let (_, first) = rows.next().await.unwrap();
        let (_, second) = rows.next().await.unwrap();
        let (_, third) = rows.next().await.unwrap();
        assert_ne!(first.rows[0].id, second.rows[0].id);
        assert_ne!(second.rows[0].id, third.rows[0].id);
        assert_eq!(rows.index(first.rows[0].id, "X"), None);
        assert_eq!(rows.index(second.rows[0].id, "X"), None);
        assert_eq!(rows.index(third.rows[0].id, "X"), Some(0));
        assert!(rows.next().await.is_none());
    }
}
