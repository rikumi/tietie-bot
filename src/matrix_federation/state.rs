use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use ruma_common::room_version_rules::StateResolutionVersion;
use ruma_common::{
    EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
};
use ruma_events::{StateEventType, TimelineEventType};
use ruma_state_res::utils::event_id_set::EventIdSet;
use ruma_state_res::{
    auth_types_for_event, check_state_dependent_auth_rules, check_state_independent_auth_rules,
    resolve, Event, StateMap,
};
use serde_json::value::RawValue as RawJsonValue;
use serde_json::Value;

use crate::matrix_federation::signing::room_version_rules;
use crate::matrix_federation::store::extract_event_id_ref;

#[derive(Debug, Clone)]
pub struct FedPdu {
    pub event_id: OwnedEventId,
    pub room_id: Option<OwnedRoomId>,
    pub sender: OwnedUserId,
    pub origin_server_ts: MilliSecondsSinceUnixEpoch,
    pub event_type: TimelineEventType,
    pub content: Arc<RawJsonValue>,
    pub state_key: Option<String>,
    pub prev_events: Vec<OwnedEventId>,
    pub auth_events: Vec<OwnedEventId>,
    pub redacts: Option<OwnedEventId>,
    pub rejected: bool,
}

impl FedPdu {
    pub fn from_value(event_id: &str, val: &Value) -> Result<Self> {
        let event_id =
            OwnedEventId::try_from(event_id).map_err(|e| anyhow!("invalid event_id {event_id}: {e}"))?;
        let room_id = val
            .get("room_id")
            .and_then(|v| v.as_str())
            .map(|s| OwnedRoomId::try_from(s).map_err(|e| anyhow!("invalid room_id {s}: {e}")))
            .transpose()?;
        let sender_str = val
            .get("sender")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("PDU missing sender"))?;
        let sender =
            OwnedUserId::try_from(sender_str).map_err(|e| anyhow!("invalid sender {sender_str}: {e}"))?;
        let ts_u64 = val
            .get("origin_server_ts")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let origin_server_ts = MilliSecondsSinceUnixEpoch(
            ts_u64
                .min((1u64 << 53) - 1)
                .try_into()
                .unwrap_or_default(),
        );
        let type_str = val
            .get("type")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("PDU missing type"))?;
        let event_type = TimelineEventType::from(type_str);
        let content_val = val.get("content").cloned().unwrap_or_else(|| Value::Object(Default::default()));
        let content_raw = RawJsonValue::from_string(serde_json::to_string(&content_val)?)?;
        let state_key = val
            .get("state_key")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let prev_events = val
            .get("prev_events")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(extract_event_id_ref)
                    .filter_map(|id| OwnedEventId::try_from(id.as_str()).ok())
                    .collect()
            })
            .unwrap_or_default();

        let auth_events = val
            .get("auth_events")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(extract_event_id_ref)
                    .filter_map(|id| OwnedEventId::try_from(id.as_str()).ok())
                    .collect()
            })
            .unwrap_or_default();

        let redacts = val
            .get("redacts")
            .and_then(|v| v.as_str())
            .or_else(|| {
                val.get("content")
                    .and_then(|c| c.get("redacts"))
                    .and_then(|v| v.as_str())
            })
            .and_then(|s| OwnedEventId::try_from(s).ok());

        Ok(Self {
            event_id,
            room_id,
            sender,
            origin_server_ts,
            event_type,
            content: Arc::from(content_raw),
            state_key,
            prev_events,
            auth_events,
            redacts,
            rejected: false,
        })
    }
}

impl Event for FedPdu {
    type Id = OwnedEventId;

    fn event_id(&self) -> &Self::Id {
        &self.event_id
    }

    fn room_id(&self) -> Option<&RoomId> {
        self.room_id.as_deref()
    }

    fn sender(&self) -> &UserId {
        &self.sender
    }

    fn origin_server_ts(&self) -> MilliSecondsSinceUnixEpoch {
        self.origin_server_ts
    }

    fn event_type(&self) -> &TimelineEventType {
        &self.event_type
    }

    fn content(&self) -> &RawJsonValue {
        &self.content
    }

    fn state_key(&self) -> Option<&str> {
        self.state_key.as_deref()
    }

    fn prev_events(&self) -> Box<dyn DoubleEndedIterator<Item = &Self::Id> + '_> {
        Box::new(self.prev_events.iter())
    }

    fn auth_events(&self) -> Box<dyn DoubleEndedIterator<Item = &Self::Id> + '_> {
        Box::new(self.auth_events.iter())
    }

    fn redacts(&self) -> Option<&Self::Id> {
        self.redacts.as_ref()
    }

    fn rejected(&self) -> bool {
        self.rejected
    }
}

pub fn select_auth_events(
    room_version: &str,
    event_type: &str,
    sender: &str,
    state_key: Option<&str>,
    content: &Value,
    current_state: &HashMap<(String, String), String>,
) -> Result<Vec<String>> {
    let rules = room_version_rules(room_version)?;
    let tl_type = TimelineEventType::from(event_type);
    let sender_id = OwnedUserId::try_from(sender)
        .map_err(|e| anyhow!("invalid sender {sender} for auth_types_for_event: {e}"))?;
    let raw_content = RawJsonValue::from_string(serde_json::to_string(content)?)?;
    let auth_types = auth_types_for_event(
        &tl_type,
        &sender_id,
        state_key,
        &raw_content,
        &rules.authorization,
    )
    .map_err(|e| anyhow!("auth_types_for_event failed: {e}"))?;

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (st, sk) in auth_types {
        if let Some(ev_id) = current_state.get(&(st.to_string(), sk)) {
            if seen.insert(ev_id.clone()) {
                out.push(ev_id.clone());
            }
        }
    }
    Ok(out)
}

pub fn check_pdu_auth(
    room_version: &str,
    pdu: &FedPdu,
    events: &HashMap<OwnedEventId, Arc<FedPdu>>,
    current_state: &HashMap<(String, String), String>,
) -> Result<()> {
    let rules = room_version_rules(room_version)?;
    let fetch_event = |id: &EventId| -> Option<Arc<FedPdu>> { events.get(id).cloned() };

    check_state_independent_auth_rules(&rules.authorization, pdu, fetch_event)
        .map_err(|e| anyhow!("state-independent auth check failed: {e}"))?;

    let fetch_state = |ev_type: &StateEventType, state_key: &str| -> Option<Arc<FedPdu>> {
        let id_str = current_state.get(&(ev_type.to_string(), state_key.to_string()))?;
        let ev_id = OwnedEventId::try_from(id_str.as_str()).ok()?;
        events.get(&ev_id).cloned()
    };

    check_state_dependent_auth_rules(&rules.authorization, pdu, fetch_state)
        .map_err(|e| anyhow!("state-dependent auth check failed: {e}"))?;

    Ok(())
}

pub fn resolve_room_state_v2(
    room_version: &str,
    state_maps: &[HashMap<(String, String), String>],
    raw_events: &HashMap<String, Value>,
) -> Result<HashMap<(String, String), String>> {
    let rules = room_version_rules(room_version)?;
    let StateResolutionVersion::V2(state_res_rules) = rules.state_res else {
        return Err(anyhow!(
            "room version {room_version} does not use State Resolution v2"
        ));
    };

    let mut parsed_events: HashMap<OwnedEventId, Arc<FedPdu>> = HashMap::new();
    for (id_str, val) in raw_events {
        if let Ok(pdu) = FedPdu::from_value(id_str, val) {
            parsed_events.insert(pdu.event_id.clone(), Arc::new(pdu));
        }
    }

    let mut typed_maps: Vec<StateMap<OwnedEventId>> = Vec::with_capacity(state_maps.len());
    let mut auth_chains: Vec<EventIdSet<OwnedEventId>> = Vec::with_capacity(state_maps.len());

    for sm in state_maps {
        let mut typed: StateMap<OwnedEventId> = HashMap::with_capacity(sm.len());
        let mut chain_set: EventIdSet<OwnedEventId> = EventIdSet::new();
        let mut queue: VecDeque<OwnedEventId> = VecDeque::new();
        let mut visited: HashSet<OwnedEventId> = HashSet::new();

        for ((ev_type, sk), ev_id_str) in sm {
            let Ok(ev_id) = OwnedEventId::try_from(ev_id_str.as_str()) else {
                continue;
            };
            typed.insert((StateEventType::from(ev_type.as_str()), sk.clone()), ev_id.clone());
            if visited.insert(ev_id.clone()) {
                queue.push_back(ev_id);
            }
        }

        while let Some(cur) = queue.pop_front() {
            chain_set.insert(cur.clone());
            if let Some(ev) = parsed_events.get(&cur) {
                for ae in &ev.auth_events {
                    if visited.insert(ae.clone()) {
                        queue.push_back(ae.clone());
                    }
                }
            }
        }

        typed_maps.push(typed);
        auth_chains.push(chain_set);
    }

    let fetch_event = |id: &EventId| -> Option<Arc<FedPdu>> { parsed_events.get(id).cloned() };
    let fetch_conflicted_subgraph = |_conflicted: &StateMap<Vec<OwnedEventId>>| -> Option<EventIdSet<OwnedEventId>> {
        Some(EventIdSet::new())
    };

    let resolved = resolve(
        &rules.authorization,
        &state_res_rules,
        typed_maps.iter(),
        auth_chains,
        fetch_event,
        fetch_conflicted_subgraph,
    )
    .map_err(|e| anyhow!("State Resolution v2 failed: {e}"))?;

    let mut out = HashMap::with_capacity(resolved.len());
    for ((st, sk), ev_id) in resolved {
        out.insert((st.to_string(), sk), ev_id.to_string());
    }
    Ok(out)
}

pub fn extract_joined_remote_servers(
    state: &HashMap<(String, String), String>,
    events: &HashMap<String, Value>,
    self_server_name: &str,
) -> Vec<String> {
    let mut servers = HashSet::new();
    for ((ev_type, state_key), ev_id) in state {
        if ev_type != "m.room.member" {
            continue;
        }
        let Some(ev) = events.get(ev_id) else {
            continue;
        };
        let membership = ev
            .get("content")
            .and_then(|c| c.get("membership"))
            .and_then(|v| v.as_str());
        if membership != Some("join") {
            continue;
        }
        if let Some((_, domain)) = state_key.split_once(':') {
            if !domain.is_empty() && domain != self_server_name {
                servers.insert(domain.to_string());
            }
        }
    }
    let mut list: Vec<String> = servers.into_iter().collect();
    list.sort();
    list
}

pub fn server_name_from_room_id(room_id: &str) -> Option<String> {
    room_id
        .split_once(':')
        .map(|(_, domain)| domain.to_string())
        .filter(|s| !s.is_empty())
}
