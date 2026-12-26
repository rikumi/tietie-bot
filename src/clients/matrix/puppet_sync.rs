use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{build_puppet_profile, MatrixApiError, MatrixUserBotClient};
use crate::clients::{ChatMembershipAction, GenericChatMember};

#[derive(Debug, Clone)]
pub(super) struct PuppetSyncTask {
    room_id: String,
    member: GenericChatMember,
    action: ChatMembershipAction,
    attempts: u8,
    not_before: Instant,
    seq: u64,
}

#[derive(Default)]
pub(super) struct PuppetSyncQueueState {
    queue: VecDeque<PuppetSyncTask>,
    next_seq: u64,
    worker_running: bool,
    in_flight: bool,
}

impl PuppetSyncQueueState {
    fn sort_by_schedule(&mut self) {
        let mut items: Vec<PuppetSyncTask> = self.queue.drain(..).collect();
        items.sort_by_key(|t| (t.not_before, t.seq));
        self.queue = items.into();
    }
}

fn extract_matrix_429_delay(err: &anyhow::Error, attempts: u8) -> Option<Duration> {
    if let Some(me) = err.downcast_ref::<MatrixApiError>() {
        if me.status_code == 429 || me.errcode == "M_LIMIT_EXCEEDED" {
            let ms = me
                .retry_after_ms
                .unwrap_or(3000 * (attempts as u64 + 1))
                .clamp(50, 60_000);
            return Some(Duration::from_millis(ms + 50));
        }
    }
    let msg = err.to_string();
    if msg.contains("429") || msg.contains("M_LIMIT_EXCEEDED") {
        return Some(Duration::from_millis(
            (3000 * (attempts as u64 + 1)).clamp(500, 60_000),
        ));
    }
    None
}

impl MatrixUserBotClient {
    pub(super) async fn maybe_enqueue_member_sync(
        &self,
        chat_id: &str,
        member: &GenericChatMember,
        action: ChatMembershipAction,
    ) {
        if member.client_name == "matrix"
            || member.user_id.trim().is_empty()
            || self.get_federation().await.is_none()
            || self
                .has_custom_puppet(&member.client_name, &member.user_id)
                .await
        {
            return;
        }
        let should_spawn = {
            let mut st = self.0.puppet_sync.lock().await;
            st.queue.retain(|t| {
                !(t.room_id == chat_id
                    && t.member.client_name == member.client_name
                    && t.member.user_id == member.user_id)
            });
            let seq = st.next_seq;
            st.next_seq = st.next_seq.wrapping_add(1);
            st.queue.push_back(PuppetSyncTask {
                room_id: chat_id.to_string(),
                member: member.clone(),
                action,
                attempts: 0,
                not_before: Instant::now(),
                seq,
            });
            st.sort_by_schedule();
            if st.worker_running {
                false
            } else {
                st.worker_running = true;
                true
            }
        };
        if should_spawn {
            let worker = self.clone();
            tokio::spawn(async move { worker.run_puppet_sync_worker().await });
        } else {
            self.0.puppet_sync_wake.notify_one();
        }
    }

    pub async fn flush_puppet_sync_queue(&self) {
        loop {
            let notified = self.0.puppet_sync_drained.notified();
            {
                let st = self.0.puppet_sync.lock().await;
                if st.queue.is_empty() && !st.in_flight && !st.worker_running {
                    return;
                }
            }
            notified.await;
        }
    }

    async fn run_puppet_sync_worker(&self) {
        loop {
            let next_task = {
                let mut st = self.0.puppet_sync.lock().await;
                if st.queue.is_empty() {
                    st.in_flight = false;
                    st.worker_running = false;
                    self.0.puppet_sync_drained.notify_waiters();
                    return;
                }
                let now = Instant::now();
                if st.queue.front().is_some_and(|t| t.not_before <= now) {
                    st.in_flight = true;
                    Ok(st.queue.pop_front().expect("non-empty queue"))
                } else {
                    let earliest = st.queue.front().map(|t| t.not_before).unwrap_or(now);
                    st.in_flight = false;
                    Err(earliest.saturating_duration_since(now))
                }
            };

            let task = match next_task {
                Ok(t) => t,
                Err(wait) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait.max(Duration::from_millis(10))) => {}
                        _ = self.0.puppet_sync_wake.notified() => {}
                    }
                    continue;
                }
            };

            if let Some(delay) = self.execute_puppet_sync_task(&task).await {
                let mut st = self.0.puppet_sync.lock().await;
                st.in_flight = false;
                let retry_at = Instant::now() + delay;
                for pending in &mut st.queue {
                    if pending.member.client_name == task.member.client_name
                        && pending.not_before < retry_at
                    {
                        pending.not_before = retry_at;
                    }
                }
                if task.attempts < 10 {
                    let seq = st.next_seq;
                    st.next_seq = st.next_seq.wrapping_add(1);
                    st.queue.push_back(PuppetSyncTask {
                        attempts: task.attempts + 1,
                        not_before: retry_at,
                        seq,
                        ..task
                    });
                } else {
                    tracing::warn!(
                        "[MatrixUserBotClient] Dropping rate-limited puppet task {}:{} in {} after {} attempts",
                        task.member.client_name,
                        task.member.user_id,
                        task.room_id,
                        task.attempts
                    );
                }
                st.sort_by_schedule();
            } else {
                self.0.puppet_sync.lock().await.in_flight = false;
            }
        }
    }

    async fn execute_puppet_sync_task(&self, task: &PuppetSyncTask) -> Option<Duration> {
        let fed = self.get_federation().await?;
        let input = build_puppet_profile(
            &task.member.client_name,
            &task.member.user_id,
            task.member.user_display_name.as_deref(),
            task.member.user_handle.as_deref(),
            task.member.user_avatar_url.as_deref(),
        );
        let mxid = fed.build_puppet_mxid(&input.source_client, &input.source_user_id);
        let existing = fed
            .store
            .get_puppet_membership(&mxid, &task.room_id)
            .await
            .ok()
            .flatten();

        match task.action {
            ChatMembershipAction::Join => {
                let formatted =
                    fed.format_puppet_displayname(&input.source_client, &input.displayname);
                if existing.as_ref().is_some_and(|m| {
                    m.membership == "join"
                        && m.last_displayname.as_deref() == Some(formatted.as_str())
                }) {
                    return None;
                }
                let via = self.via_server_name().await;
                if let Err(err) = fed
                    .ensure_puppet_joined(
                        &task.room_id,
                        &input,
                        via.as_deref(),
                        Some(self.make_invite_callback(true)),
                    )
                    .await
                {
                    if let Some(delay) = extract_matrix_429_delay(&err, task.attempts) {
                        tracing::info!(
                            "[MatrixUserBotClient] 429 rate-limited pre-join {}:{} in {}, deferring to queue tail ({}ms)",
                            task.member.client_name,
                            task.member.user_id,
                            task.room_id,
                            delay.as_millis()
                        );
                        return Some(delay);
                    }
                    tracing::warn!(
                        "[MatrixUserBotClient] Pre-provision puppet for {}:{} in {} failed: {err:#}",
                        task.member.client_name,
                        task.member.user_id,
                        task.room_id
                    );
                }
            }
            ChatMembershipAction::Leave => {
                if !existing.as_ref().is_some_and(|m| m.membership == "join") {
                    return None;
                }
                if let Err(err) = fed.leave_room(&task.room_id, &mxid).await {
                    if let Some(delay) = extract_matrix_429_delay(&err, task.attempts) {
                        return Some(delay);
                    }
                    tracing::warn!(
                        "[MatrixUserBotClient] Remove puppet {mxid} from {} failed: {err:#}",
                        task.room_id
                    );
                }
            }
        }
        None
    }
}
