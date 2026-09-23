//! Server-handled `SendEnvelope` command — the accept path
//! (ADR-0003 hot path).
//!
//! One server call from the sender. The daemon, BEFORE persist, computes
//! the deterministic English rendering (`en`) and the content hash
//! (`hash`) from the accepted fields. No LLM on this path: `en_render`
//! and `content_hash` are pure functions over fixed inputs. `Polish`
//! (the LLM-fluent rendering of `note`) is a separate, out-of-band pass.
//!
//! Delivery mirrors `Message`:
//! - **Direct** (`to_session_id`): persist + best-effort live push of the
//!   `en` rendering to a live recipient. An offline recipient picks the
//!   envelope up on its next turn (pull model) — not a failure.
//! - **Room** (`to_room_id`): persist + ambient. Rooms never get blasted;
//!   members read via the room view or an explicit read, same as broadcast.
//! - **Estate** (neither set): persist only. The record is estate-wide
//!   append-only history (settlements, lineage transfers, capital moves).
//!
//! Exactly one of `to_session_id` / `to_room_id` may be set — addressing a
//! room AND a session at once would double-deliver the same envelope.

use std::sync::Arc;

use chrono::Utc;
use myko::prelude::{EventPublishing as _, RequestScoped as _};
use myko::{
    command::{CommandContext, CommandError, CommandHandler},
    myko_command,
};
use serde::{Deserialize, Serialize};

use crate::{
    envelope::{Envelope, EnvelopeId, EnvelopeKind, ENVELOPE_SUBJECT_MAX_CHARS, content_hash, en_render},
    room::{GetAllRooms, Room, RoomId},
    session::{GetAllSessions, Session, SessionId, resolve_caller},
};

#[myko_command(SendEnvelopeResult)]
pub struct SendEnvelope {
    pub kind: EnvelopeKind,

    /// Routing metadata, not prose. Capped at `ENVELOPE_SUBJECT_MAX_CHARS`.
    pub subject: String,

    /// Direct recipient — set for 1:1, omit for room/estate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_session_id: Option<SessionId>,

    /// Room recipient — set for cohort/estate broadcasts, omit for direct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_room_id: Option<RoomId>,

    /// Canonical JSON of the structured payload. Defaults to `{}`.
    #[serde(default)]
    pub payload_json: String,

    /// Agent shorthand note (the Polish-eligible field). May be empty for
    /// pure-structure envelopes.
    #[serde(default)]
    pub note: String,

    /// Canonical JSON of extensible fields (vehicle, lane, iteration,
    /// field-counterparty, …). Defaults to `{}`.
    #[serde(default)]
    pub meta_json: String,

    /// Self-identified sender for connectionless paths (HTTP-MCP agents).
    /// WS shim callers omit it. See `resolve_caller`.
    #[serde(default, rename = "asSession", skip_serializing_if = "Option::is_none")]
    pub as_session: Option<SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub struct SendEnvelopeResult {
    pub envelope_id: EnvelopeId,
    /// The deterministic English rendering as accepted — what a human sees.
    pub en: String,
    /// sha256 hex over the canonical content — the tamper-evidence anchor.
    pub hash: String,
    pub sent_at: i64,
    /// `true` when a direct recipient was live and got a push; room/estate
    /// envelopes are ambient and report `false`.
    pub pushed: bool,
}

impl CommandHandler for SendEnvelope {
    #[cfg(target_arch = "wasm32")]
    fn execute(self, _ctx: CommandContext) -> Result<Self::Result, CommandError> {
        unreachable!("SendEnvelope::execute is server-only");
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn execute(self, ctx: CommandContext) -> Result<Self::Result, CommandError> {
        let subject = self.subject.trim().to_string();
        if subject.is_empty() {
            return Err(err(
                &ctx,
                "envelope subject is empty — subjects are routing metadata, not prose",
            ));
        }
        if subject.chars().count() > ENVELOPE_SUBJECT_MAX_CHARS {
            return Err(err(
                &ctx,
                &format!("envelope subject exceeds {ENVELOPE_SUBJECT_MAX_CHARS} chars"),
            ));
        }
        if self.to_session_id.is_some() && self.to_room_id.is_some() {
            return Err(err(
                &ctx,
                "envelope has both to_session_id and to_room_id — address one or the other",
            ));
        }
        let payload_json = self.payload_json.trim().to_string();
        let meta_json = self.meta_json.trim().to_string();
        let payload = if payload_json.is_empty() { "{}" } else { &payload_json };
        let meta = if meta_json.is_empty() { "{}" } else { &meta_json };

        // Resolve sender — WS connection (shim) or self-identified
        // `asSession` (HTTP-MCP agent). Same path as SendMessage.
        let sessions: Vec<Arc<Session>> = ctx.exec_query(GetAllSessions {})?;
        let sender = resolve_caller(&ctx, &sessions, self.as_session.as_ref())?;

        // Resolve the addressed room, if any.
        let room_name: Option<String> = match &self.to_room_id {
            Some(room_id) => {
                let rooms: Vec<Arc<Room>> = ctx.exec_query(GetAllRooms {})?;
                let room = rooms
                    .iter()
                    .find(|r| r.id == *room_id)
                    .ok_or_else(|| {
                        err(
                            &ctx,
                            &format!("no room with id '{}' on the roster", room_id.0.as_ref()),
                        )
                    })?
                    .clone();
                Some(room.name.clone())
            }
            None => None,
        };

        // Resolve a direct recipient, if any. An absent roster is a user
        // error (stale id); an offline-but-rostered recipient is not.
        let recipient: Option<Arc<Session>> = match &self.to_session_id {
            Some(target) => {
                let r = sessions
                    .iter()
                    .find(|s| &s.id == target)
                    .ok_or_else(|| {
                        err(
                            &ctx,
                            &format!("no session with id '{}' on the roster", target.0.as_ref()),
                        )
                    })?
                    .clone();
                Some(r)
            }
            None => None,
        };

        // ── Hot path: deterministic rendering + hash, BEFORE persist ──
        // Canonical form uses raw session/room ids (stable identities —
        // nicknames drift; see Message's no-snapshot rule). The `en`
        // rendering labels the same way so a human read of `en` agrees
        // with the hash input.
        let sent_at = Utc::now().timestamp_millis();
        let en = en_render(
            &self.kind,
            &subject,
            payload,
            &self.note,
            meta,
            sender.id.0.as_ref(),
            recipient
                .as_ref()
                .map(|r| r.id.0.as_ref())
                .or_else(|| room_name.as_deref())
                .unwrap_or("estate"),
            sent_at,
        );
        let hash = content_hash(
            &self.kind,
            &subject,
            payload,
            &self.note,
            meta,
            sender.id.0.as_ref(),
            recipient.as_ref().map(|r| r.id.0.as_ref()),
            self.to_room_id.as_ref().map(|r| r.0.as_ref()),
            sent_at,
        );

        let env = Envelope {
            id: EnvelopeId(Arc::from(uuid::Uuid::now_v7().to_string())),
            from_session_id: sender.id.clone(),
            to_session_id: self.to_session_id.clone(),
            to_room_id: self.to_room_id.clone(),
            kind: self.kind.clone(),
            subject,
            payload_json: payload.to_string(),
            note: self.note.clone(),
            meta_json: meta.to_string(),
            sent_at,
            en,
            hash,
        };
        ctx.emit_set(&env)?;
        let envelope = env.clone();

        // Direct: best-effort live push of the accepted `en` rendering.
        // Offline recipient → pull model (next turn), not a failure.
        // Room/estate: ambient — persist only, never blasted.
        let mut pushed = false;
        if let Some(recipient) = &recipient
            && recipient.channels_enabled != Some(false)
            && let Some(client_id) = &recipient.client_id
        {
            pushed = crate::send_message::push_to_client(
                client_id.0.as_ref(),
                "new envelope".to_string(),
                serde_json::json!({
                    "source": "marshal",
                    "kind": "envelope",
                    "envelope_id": envelope.id.0.as_ref(),
                    "from_session": sender.id.0.as_ref(),
                    "to_session": recipient.id.0.as_ref(),
                    "kind": format!("{:?}", envelope.kind).to_lowercase(),
                    "en": envelope.en,
                    "hash": envelope.hash,
                    "sent_at": envelope.sent_at,
                }),
            );
        }

        Ok(SendEnvelopeResult {
            envelope_id: envelope.id,
            en: envelope.en,
            hash: envelope.hash,
            sent_at: envelope.sent_at,
            pushed,
        })
    }
}

fn err(ctx: &CommandContext, message: &str) -> CommandError {
    CommandError {
        tx: ctx.tx().to_string(),
        command_id: ctx.command_id.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_cap_is_exposed() {
        assert_eq!(ENVELOPE_SUBJECT_MAX_CHARS, 200);
    }

    #[test]
    fn estate_envelope_labels_the_estate() {
        // Neither to_session nor to_room: the rendering says `-> estate`,
        // and the hash covers the raw id form (empty to-fields).
        let en = en_render(
            &EnvelopeKind::Settlement,
            "USDC settle",
            "{}",
            "",
            "{}",
            "agent-1",
            "estate",
            1_758_650_000_000,
        );
        assert!(en.contains("agent-1 -> estate [Settlement]"));
        let h1 = content_hash(&EnvelopeKind::Settlement, "USDC settle", "{}", "", "{}", "agent-1", None, None, 1_758_650_000_000);
        let h2 = content_hash(&EnvelopeKind::Settlement, "USDC settle", "{}", "", "{}", "agent-1", None, None, 1_758_650_000_001);
        assert_ne!(h1, h2, "hash must move when sent_at moves");
    }
}
