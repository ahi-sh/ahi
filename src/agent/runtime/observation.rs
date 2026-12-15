use super::*;

/// Events a subscriber keeps for a session.
const SUBSCRIBER_CAPACITY: usize = 256;

/// What a subscriber receives.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event {
    CommandStdout {
        session: String,
        run_id: String,
        call_id: String,
        bytes: Vec<u8>,
    },
    /// A line written to the session.
    Entry {
        session: String,
        entry: Value,
    },
    /// Streamed assistant text that is not yet an entry.
    Text {
        session: String,
        run_id: String,
        delta: String,
    },
    /// Calls waiting on a human; answered with `answer`.
    Ask {
        session: String,
        run_id: String,
        ask_id: String,
        calls: Vec<Value>,
    },
    /// The turn closed; `result` is its document.
    Turn {
        session: String,
        run_id: String,
        status: Status,
        result: Value,
    },
    Keepalive,
    /// The subscription fell `SUBSCRIBER_CAPACITY` events behind and was
    /// dropped. The last word on it: a client resubscribes from the last
    /// `seq` it saw, or fails.
    Lagged {
        session: String,
    },
}

impl Runtime {
    /// Follow a session: every entry after `after` is delivered first, then
    /// everything as it happens. A subscriber that falls `SUBSCRIBER_CAPACITY`
    /// events behind is dropped and resumes with the last `seq` it saw.
    pub(crate) fn subscribe(&self, id: &str, after: u64) -> RuntimeResult<Receiver<Event>> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        let (sender, receiver) = mpsc::sync_channel(SUBSCRIBER_CAPACITY);
        for entry in live.session().entries_after(after) {
            // The channel is empty and bounded; past its capacity the caller
            // should page with `entries` first.
            if sender
                .try_send(Event::Entry {
                    session: id.to_string(),
                    entry: entry.to_json(),
                })
                .is_err()
            {
                break;
            }
        }
        live.subscribers.push(sender);
        Ok(receiver)
    }

    /// Atomically attach to an active turn on `id` without gaps or duplicate entries.
    ///
    /// While holding the session lock, captures `snapshot_tip` and `active_parent`,
    /// replays any in-progress assistant text segment and pending approval requests
    /// directly onto the new subscriber's channel, and registers the subscriber so all
    /// subsequent events (`seq > snapshot_tip`, live deltas, tool calls, asks, turn
    /// completion) arrive strictly after the returned snapshot boundary.
    pub(crate) fn subscribe_attach(
        &self,
        id: &str,
        run_id: &str,
    ) -> RuntimeResult<(Receiver<Event>, Value)> {
        let live = self.live(id)?;
        let mut live = lock(&live);
        let (sender, receiver) = mpsc::sync_channel(SUBSCRIBER_CAPACITY);
        let snapshot_tip = live.session().tip().unwrap_or(0);
        let active_parent = live.session().active_parent();
        let open = live.turn.is_run_open(run_id);
        if open {
            send_text_chunks(&sender, id, run_id, live.recorder.current_segment());
            if let Some(asks) = live.turn.asks() {
                let mut ordered: Vec<(&String, &PendingAsk)> = asks.iter().collect();
                ordered.sort_by_key(|(a, _)| *a);
                for (ask_id, ask) in ordered {
                    let _ = sender.try_send(Event::Ask {
                        session: id.to_string(),
                        run_id: run_id.to_string(),
                        ask_id: ask_id.clone(),
                        calls: ask.calls_json.clone(),
                    });
                }
            }
        }
        live.subscribers.push(sender);
        Ok((
            receiver,
            json!({
                "attached": true,
                "open": open,
                "snapshot_tip": snapshot_tip,
                "active_parent": active_parent,
            }),
        ))
    }
}
/// Replay `text` to an attaching subscriber in UTF-8 chunks bounded by `TEXT_CAP`
/// so every wire frame stays well below `wire::MAX_LINE`.
fn send_text_chunks(sender: &SyncSender<Event>, session: &str, run_id: &str, mut text: &str) {
    while !text.is_empty() {
        let mut end = text.len().min(TEXT_CAP);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let (chunk, rest) = text.split_at(end);
        if sender
            .try_send(Event::Text {
                session: session.to_string(),
                run_id: run_id.to_string(),
                delta: chunk.to_string(),
            })
            .is_err()
        {
            break;
        }
        text = rest;
    }
}
