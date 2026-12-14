use std::collections::{HashMap, HashSet};

use crate::models::{
    BackgroundSyncPayload, DeliveryState, InitialDataResponse, NexusChannel, NexusMessage,
    NexusUser, OutboxItem, OutboxState, canonicalize_channel_id,
};

#[derive(Debug, Clone, Default)]
pub struct AppState {
    pub current_user_id: Option<String>,
    pub active_channel_id: Option<String>,
    pub active_origin: String,
    pub route_16k_capped: bool,
    pub transport_label: String,
    pub channels: Vec<NexusChannel>,
    pub users: HashMap<String, NexusUser>,
    pub online_user_ids: HashSet<String>,
    pub messages_by_channel: HashMap<String, Vec<NexusMessage>>,
    pub last_activity_by_channel: HashMap<String, i64>,
    pub unread_counts: HashMap<String, u32>,
    pub unread_mentions: HashMap<String, Vec<String>>,
    pub read_receipts: HashMap<String, HashMap<String, i64>>,
    pub outbox: Vec<OutboxItem>,
    pub last_sync_ms: i64,
}

impl AppState {
    /// Returns channels sorted for the sidebar:
    /// - DM channels (`kind == "dm"`) sorted strictly by latest activity (`last_activity_ms DESC`)!
    /// - Server/group/saved channels preserve server ordering with activity tie-breaker.
    pub fn sorted_dm_channels(&self) -> Vec<&NexusChannel> {
        let mut dms: Vec<&NexusChannel> = self.channels.iter().filter(|c| c.is_dm()).collect();
        dms.sort_by(|a, b| {
            let ta = self
                .last_activity_by_channel
                .get(&a.id)
                .copied()
                .unwrap_or(0);
            let tb = self
                .last_activity_by_channel
                .get(&b.id)
                .copied()
                .unwrap_or(0);
            tb.cmp(&ta).then_with(|| a.name.cmp(&b.name))
        });
        dms
    }

    pub fn active_messages(&self) -> &[NexusMessage] {
        let Some(ref ch) = self.active_channel_id else {
            return &[];
        };
        self.messages_by_channel
            .get(ch)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

#[derive(Debug, Clone)]
pub enum CoreAction {
    Bootstrap(InitialDataResponse),
    SetActiveChannel {
        channel_id: String,
        now_ms: i64,
    },
    ReceiveMessage(NexusMessage),
    QueueOutgoingMessage {
        client_temp_id: String,
        channel_id: String,
        text: String,
        payload_json: String,
        timestamp_ms: i64,
        is_e2ee: bool,
    },
    OutgoingMessageAcked {
        client_temp_id: String,
        server_message: NexusMessage,
    },
    OutgoingMessageFailed {
        client_temp_id: String,
        channel_id: String,
        error: String,
        now_ms: i64,
    },
    DeleteMessage {
        channel_id: String,
        message_id: String,
    },
    ClearChannel {
        channel_id: String,
    },
    MarkViewOnceConsumed {
        channel_id: String,
        message_id: String,
        consumed_by: Option<Vec<String>>,
    },
    SetOnlineUsers(Vec<String>),
    UpdateReadReceipt {
        channel_id: String,
        user_id: String,
        timestamp_ms: i64,
    },
    ApplyBackgroundSync(BackgroundSyncPayload),
    UpdateTransportStatus {
        origin: String,
        route_16k_capped: bool,
        label: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEffect {
    PersistMessage(Box<NexusMessage>),
    DeleteMessageFromStore {
        message_id: String,
    },
    ClearChannelInStore {
        channel_id: String,
    },
    MarkViewOnceConsumedInStore {
        message_id: String,
        consumed_by: Option<Vec<String>>,
    },
    EvictE2eePlaintext {
        message_id: String,
    },
    EnqueueOutbox(OutboxItem),
    RemoveOutbox {
        client_temp_id: String,
    },
    SendReadReceipt {
        channel_id: String,
        timestamp_ms: i64,
    },
    PersistReadReceipt {
        channel_id: String,
        user_id: String,
        timestamp_ms: i64,
    },
}

/// Pure, deterministic headless state reducer shared across Desktop (GPUI) and Mobile (UniFFI).
pub fn reduce(state: &mut AppState, action: CoreAction) -> Vec<CoreEffect> {
    let mut effects = Vec::new();
    match action {
        CoreAction::Bootstrap(init) => {
            if let Some(u) = init.user {
                state.current_user_id = Some(u.id.clone());
                state.users.insert(u.id.clone(), u);
            }
            for u in init.users {
                state.users.insert(u.id.clone(), u);
            }
            state.online_user_ids = init.online_users.into_iter().map(|u| u.id).collect();
            state.channels = init
                .channels
                .into_iter()
                .map(|mut ch| {
                    ch.id = canonicalize_channel_id(&ch.id);
                    ch
                })
                .collect();
            for (ch_id, receipts) in init.read_receipts {
                let canon = canonicalize_channel_id(&ch_id);
                let entry = state.read_receipts.entry(canon).or_default();
                for (uid, ts) in receipts {
                    entry
                        .entry(uid)
                        .and_modify(|cur| *cur = (*cur).max(ts))
                        .or_insert(ts);
                }
            }
            if let Some(ts) = init.server_time {
                state.last_sync_ms = state.last_sync_ms.max(ts);
            }
            if state.active_channel_id.is_none()
                && let Some(first) = state.channels.first()
            {
                state.active_channel_id = Some(first.id.clone());
            }
        }

        CoreAction::SetActiveChannel { channel_id, now_ms } => {
            let canon = canonicalize_channel_id(&channel_id);
            state.active_channel_id = Some(canon.clone());
            state.unread_counts.insert(canon.clone(), 0);
            state.unread_mentions.remove(&canon);

            let latest_ts = state
                .messages_by_channel
                .get(&canon)
                .and_then(|list| list.last())
                .map(|m| m.timestamp)
                .unwrap_or(now_ms);
            if let Some(ref me) = state.current_user_id {
                state
                    .read_receipts
                    .entry(canon.clone())
                    .or_default()
                    .entry(me.clone())
                    .and_modify(|cur| *cur = (*cur).max(latest_ts))
                    .or_insert(latest_ts);
                effects.push(CoreEffect::PersistReadReceipt {
                    channel_id: canon.clone(),
                    user_id: me.clone(),
                    timestamp_ms: latest_ts,
                });
            }
            effects.push(CoreEffect::SendReadReceipt {
                channel_id: canon,
                timestamp_ms: latest_ts,
            });
        }

        CoreAction::ReceiveMessage(incoming) => {
            merge_message_into_state(state, incoming, &mut effects);
        }

        CoreAction::QueueOutgoingMessage {
            client_temp_id,
            channel_id,
            text,
            payload_json,
            timestamp_ms,
            is_e2ee,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            let me_id = state
                .current_user_id
                .clone()
                .unwrap_or_else(|| "local_user".to_string());
            let (display_name, avatar, role) = state
                .users
                .get(&me_id)
                .map(|u| {
                    (
                        u.effective_display_name().to_string(),
                        u.avatar.clone(),
                        u.role.clone(),
                    )
                })
                .unwrap_or_else(|| ("Вы".to_string(), "🚀".to_string(), "user".to_string()));

            let optimistic = NexusMessage {
                id: client_temp_id.clone(),
                channel_id: canon.clone(),
                user_id: me_id,
                display_name,
                avatar,
                role,
                text: if is_e2ee {
                    "🔒 Зашифрованное сообщение".to_string()
                } else {
                    text.clone()
                },
                decrypted_text: if is_e2ee { Some(text.clone()) } else { None },
                timestamp: timestamp_ms,
                client_temp_id: Some(client_temp_id.clone()),
                delivery_state: Some(DeliveryState::Sending),
                ..Default::default()
            };

            let list = state.messages_by_channel.entry(canon.clone()).or_default();
            list.push(optimistic.clone());
            bump_channel_activity(state, &canon, timestamp_ms);

            // E2EE plaintext is NEVER written to outbox text on disk — store masked placeholder!
            let outbox_item = OutboxItem {
                client_temp_id: client_temp_id.clone(),
                channel_id: canon,
                text: if is_e2ee {
                    "🔒 Зашифрованное сообщение".to_string()
                } else {
                    text
                },
                payload_json,
                state: OutboxState::Sending,
                retry_count: 0,
                last_error: None,
                created_at: timestamp_ms,
                updated_at: timestamp_ms,
            };
            state.outbox.push(outbox_item.clone());
            effects.push(CoreEffect::EnqueueOutbox(outbox_item));
            effects.push(CoreEffect::PersistMessage(Box::new(optimistic)));
        }

        CoreAction::OutgoingMessageAcked {
            client_temp_id,
            mut server_message,
        } => {
            if server_message.client_temp_id.is_none() {
                server_message.client_temp_id = Some(client_temp_id.clone());
            }
            server_message.delivery_state = None;
            server_message.delivery_error = None;
            state.outbox.retain(|o| o.client_temp_id != client_temp_id);
            effects.push(CoreEffect::RemoveOutbox { client_temp_id });
            merge_message_into_state(state, server_message, &mut effects);
        }

        CoreAction::OutgoingMessageFailed {
            client_temp_id,
            channel_id,
            error,
            now_ms,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon)
                && let Some(msg) = list.iter_mut().find(|m| {
                    m.client_temp_id.as_deref() == Some(&client_temp_id) || m.id == client_temp_id
                })
            {
                msg.delivery_state = Some(DeliveryState::Failed);
                msg.delivery_error = Some(error.clone());
            }
            if let Some(item) = state
                .outbox
                .iter_mut()
                .find(|o| o.client_temp_id == client_temp_id)
            {
                item.state = OutboxState::Failed;
                item.retry_count = item.retry_count.saturating_add(1);
                item.last_error = Some(error);
                item.updated_at = now_ms;
                effects.push(CoreEffect::EnqueueOutbox(item.clone()));
            }
        }

        CoreAction::DeleteMessage {
            channel_id,
            message_id,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon) {
                list.retain(|m| m.id != message_id);
            }
            effects.push(CoreEffect::DeleteMessageFromStore {
                message_id: message_id.clone(),
            });
            effects.push(CoreEffect::EvictE2eePlaintext { message_id });
        }

        CoreAction::ClearChannel { channel_id } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(removed) = state.messages_by_channel.remove(&canon) {
                for m in removed {
                    if m.is_e2ee() {
                        effects.push(CoreEffect::EvictE2eePlaintext { message_id: m.id });
                    }
                }
            }
            effects.push(CoreEffect::ClearChannelInStore { channel_id: canon });
        }

        CoreAction::MarkViewOnceConsumed {
            channel_id,
            message_id,
            consumed_by,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            if let Some(list) = state.messages_by_channel.get_mut(&canon)
                && let Some(msg) = list.iter_mut().find(|m| m.id == message_id)
            {
                *msg = msg.scrub_consumed_view_once(consumed_by.clone());
            }
            effects.push(CoreEffect::MarkViewOnceConsumedInStore {
                message_id: message_id.clone(),
                consumed_by,
            });
            effects.push(CoreEffect::EvictE2eePlaintext { message_id });
        }

        CoreAction::SetOnlineUsers(ids) => {
            state.online_user_ids = ids.into_iter().collect();
        }

        CoreAction::UpdateReadReceipt {
            channel_id,
            user_id,
            timestamp_ms,
        } => {
            let canon = canonicalize_channel_id(&channel_id);
            state
                .read_receipts
                .entry(canon.clone())
                .or_default()
                .entry(user_id.clone())
                .and_modify(|cur| *cur = (*cur).max(timestamp_ms))
                .or_insert(timestamp_ms);
            effects.push(CoreEffect::PersistReadReceipt {
                channel_id: canon,
                user_id,
                timestamp_ms,
            });
        }

        CoreAction::ApplyBackgroundSync(sync) => {
            state.last_sync_ms = state.last_sync_ms.max(sync.server_time);
            if let Some(channels) = sync.channels {
                state.channels = channels
                    .into_iter()
                    .map(|mut c| {
                        c.id = canonicalize_channel_id(&c.id);
                        c
                    })
                    .collect();
            }
            for del_id in sync.deleted_message_ids {
                for list in state.messages_by_channel.values_mut() {
                    list.retain(|m| m.id != del_id);
                }
                effects.push(CoreEffect::DeleteMessageFromStore {
                    message_id: del_id.clone(),
                });
                effects.push(CoreEffect::EvictE2eePlaintext { message_id: del_id });
            }
            for msg in sync.messages {
                merge_message_into_state(state, msg, &mut effects);
            }
            for (ch_id, receipts) in sync.read_receipts {
                let canon = canonicalize_channel_id(&ch_id);
                let entry = state.read_receipts.entry(canon.clone()).or_default();
                for (uid, ts) in receipts {
                    entry
                        .entry(uid.clone())
                        .and_modify(|cur| *cur = (*cur).max(ts))
                        .or_insert(ts);
                    effects.push(CoreEffect::PersistReadReceipt {
                        channel_id: canon.clone(),
                        user_id: uid,
                        timestamp_ms: ts,
                    });
                }
            }
        }

        CoreAction::UpdateTransportStatus {
            origin,
            route_16k_capped,
            label,
        } => {
            state.active_origin = origin;
            state.route_16k_capped = route_16k_capped;
            state.transport_label = label;
        }
    }
    effects
}

fn merge_message_into_state(
    state: &mut AppState,
    mut incoming: NexusMessage,
    effects: &mut Vec<CoreEffect>,
) {
    incoming.channel_id = canonicalize_channel_id(&incoming.channel_id);
    let canon = incoming.channel_id.clone();

    let list = state.messages_by_channel.entry(canon.clone()).or_default();

    // Check existing row by real `id` OR optimistic `client_temp_id`
    let existing_idx = list.iter().position(|m| {
        m.id == incoming.id
            || incoming
                .client_temp_id
                .as_deref()
                .is_some_and(|tid| m.id == tid || m.client_temp_id.as_deref() == Some(tid))
    });

    let is_brand_new = existing_idx.is_none();
    if let Some(idx) = existing_idx {
        // Monotonic view_once_consumed preservation!
        let prev = &list[idx];
        if prev.view_once_consumed.unwrap_or(false) {
            incoming = incoming.scrub_consumed_view_once(prev.view_once_consumed_by.clone());
        } else if incoming.decrypted_text.is_none()
            && prev.decrypted_text.is_some()
            && prev.e2ee == incoming.e2ee
        {
            // Keep RAM-decrypted text when server ack echoes identical ciphertext
            incoming.decrypted_text = prev.decrypted_text.clone();
            incoming.e2ee_att_meta = prev.e2ee_att_meta.clone();
        }
        list[idx] = incoming.clone();
    } else {
        list.push(incoming.clone());
    }

    list.sort_by_key(|m| m.timestamp);
    bump_channel_activity(state, &canon, incoming.timestamp);

    if let Some(ref tid) = incoming.client_temp_id {
        state.outbox.retain(|o| o.client_temp_id != *tid);
    }

    // Update unread & mention counters if message is new, from another user, and not in active channel
    let is_from_me = state.current_user_id.as_deref() == Some(incoming.user_id.as_str());
    let is_active = state.active_channel_id.as_deref() == Some(canon.as_str());
    if is_brand_new && !is_from_me && !is_active {
        *state.unread_counts.entry(canon.clone()).or_insert(0) += 1;
        if let Some(ref me_id) = state.current_user_id
            && incoming.mentions.as_ref().is_some_and(|ms| {
                ms.iter()
                    .any(|m| m == me_id || m == "all" || m == "everyone")
            })
        {
            state
                .unread_mentions
                .entry(canon.clone())
                .or_default()
                .push(incoming.id.clone());
        }
    }

    effects.push(CoreEffect::PersistMessage(Box::new(incoming)));
}

fn bump_channel_activity(state: &mut AppState, canon_channel_id: &str, timestamp_ms: i64) {
    state
        .last_activity_by_channel
        .entry(canon_channel_id.to_string())
        .and_modify(|cur| *cur = (*cur).max(timestamp_ms))
        .or_insert(timestamp_ms);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_optimistic_message_and_sorts_dms_by_latest_activity() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("general".into()),
            channels: vec![
                NexusChannel {
                    id: "general".into(),
                    name: "Основной".into(),
                    kind: "text".into(),
                    ..Default::default()
                },
                NexusChannel {
                    id: "dm:usr_alice_usr_me".into(),
                    name: "Alice".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
                NexusChannel {
                    id: "dm:usr_bob_usr_me".into(),
                    name: "Bob".into(),
                    kind: "dm".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        // Queue optimistic message in general
        let eff1 = reduce(
            &mut state,
            CoreAction::QueueOutgoingMessage {
                client_temp_id: "tmp_1".into(),
                channel_id: "general".into(),
                text: "Hello GPUI".into(),
                payload_json: "{}".into(),
                timestamp_ms: 1000,
                is_e2ee: false,
            },
        );
        assert!(
            eff1.iter()
                .any(|e| matches!(e, CoreEffect::EnqueueOutbox(_)))
        );
        assert_eq!(state.messages_by_channel["general"].len(), 1);
        assert_eq!(
            state.messages_by_channel["general"][0].delivery_state,
            Some(DeliveryState::Sending)
        );

        // Server confirms with real ID + same client_temp_id -> replaces in place, no duplicate!
        reduce(
            &mut state,
            CoreAction::OutgoingMessageAcked {
                client_temp_id: "tmp_1".into(),
                server_message: NexusMessage {
                    id: "srv_msg_1".into(),
                    channel_id: "general".into(),
                    user_id: "usr_me".into(),
                    text: "Hello GPUI".into(),
                    timestamp: 1005,
                    client_temp_id: Some("tmp_1".into()),
                    ..Default::default()
                },
            },
        );
        assert_eq!(state.messages_by_channel["general"].len(), 1);
        assert_eq!(state.messages_by_channel["general"][0].id, "srv_msg_1");
        assert!(
            state.messages_by_channel["general"][0]
                .delivery_state
                .is_none()
        );
        assert!(state.outbox.is_empty());

        // Incoming DM messages: Bob texts later than Alice -> Bob bubbles to top of DM list!
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "m_a".into(),
                channel_id: "dm:usr_me_usr_alice".into(),
                user_id: "usr_alice".into(),
                text: "Old msg".into(),
                timestamp: 2000,
                ..Default::default()
            }),
        );
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "m_b".into(),
                channel_id: "dm:usr_me_usr_bob".into(),
                user_id: "usr_bob".into(),
                text: "Newest msg @usr_me".into(),
                mentions: Some(vec!["usr_me".into()]),
                timestamp: 5000,
                ..Default::default()
            }),
        );

        let dms = state.sorted_dm_channels();
        assert_eq!(dms[0].id, "dm:usr_bob_usr_me");
        assert_eq!(dms[1].id, "dm:usr_alice_usr_me");
        assert_eq!(state.unread_counts.get("dm:usr_bob_usr_me"), Some(&1));
        assert_eq!(
            state.unread_mentions.get("dm:usr_bob_usr_me").map(Vec::len),
            Some(1)
        );

        // Opening Bob's DM resets unread & mentions and emits SendReadReceipt
        let eff_open = reduce(
            &mut state,
            CoreAction::SetActiveChannel {
                channel_id: "dm:usr_bob_usr_me".into(),
                now_ms: 6000,
            },
        );
        assert_eq!(state.unread_counts.get("dm:usr_bob_usr_me"), Some(&0));
        assert!(!state.unread_mentions.contains_key("dm:usr_bob_usr_me"));
        assert!(eff_open.iter().any(|e| matches!(
            e,
            CoreEffect::SendReadReceipt {
                timestamp_ms: 5000,
                ..
            }
        )));
    }

    #[test]
    fn monotonic_view_once_cannot_be_reverted_by_stale_event() {
        let mut state = AppState {
            current_user_id: Some("usr_me".into()),
            active_channel_id: Some("general".into()),
            ..Default::default()
        };

        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "vo_1".into(),
                channel_id: "general".into(),
                user_id: "usr_peer".into(),
                text: "Secret".into(),
                view_once: Some(true),
                timestamp: 1000,
                ..Default::default()
            }),
        );
        reduce(
            &mut state,
            CoreAction::MarkViewOnceConsumed {
                channel_id: "general".into(),
                message_id: "vo_1".into(),
                consumed_by: Some(vec!["usr_me".into()]),
            },
        );
        // Stale sync arrives saying view_once_consumed = false
        reduce(
            &mut state,
            CoreAction::ReceiveMessage(NexusMessage {
                id: "vo_1".into(),
                channel_id: "general".into(),
                user_id: "usr_peer".into(),
                text: "Secret leaked again?".into(),
                view_once: Some(true),
                view_once_consumed: Some(false),
                timestamp: 1000,
                ..Default::default()
            }),
        );

        let m = &state.messages_by_channel["general"][0];
        assert_eq!(m.view_once_consumed, Some(true));
        assert_eq!(m.text, crate::models::VIEW_ONCE_CONSUMED_TEXT);
    }
}
