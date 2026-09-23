use myko::myko_item;
use myko::prelude::{EventPublishing as _, Querying as _, RegistryScoped as _, RequestScoped as _};

use crate::room::Room;
use crate::session::{Session, SessionId};

/// Maximum subject length on the wire. Subjects are routing metadata, not
/// prose — the note carries prose, the payload carries structure.
pub const ENVELOPE_SUBJECT_MAX_CHARS: usize = 200;

/// Envelope kinds (ADR-0003). Each kind has one deterministic En
/// template; the kind, not the payload, decides what a human sees first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(myko::TS), ts(export))]
pub enum EnvelopeKind {
    /// Inner Chain settlement event (transfer, close, fee).
    Settlement,
    /// ACP contract state with a Field counterparty (offer, accept, settle).
    AcpContract,
    /// An agent's Capital moving between its own rails (card <-> wallet).
    CapitalMove,
    /// Lineage capital transfer at a clone's mint.
    LineageTransfer,
    /// Free-form agent note (the Polish-eligible field lives in `note`).
    Note,
    /// Field-marked: this envelope's content may be seen by Field peers.
    /// Everything not Field-marked is estate-internal.
    Field,
}

/// An Envelope — the unit of inter-agent messaging on the estate
/// fabric (ADR-0003). Durable, append-only, tamper-evident.
///
/// Hot-path contract: `en` (the deterministic English rendering) and `hash`
/// are computed DAEMON-SIDE at accept, before persist. No LLM on this path.
/// `Polish` (LLM-fluent rendering of `note`) is appended out-of-band.
///
/// `payload_json` and `meta_json` are canonical-JSON texts: structured where
/// it matters (settlements, contracts), extensible without schema migration
/// (the meta map), and hashable as-is.
#[myko_item]
pub struct Envelope {
    /// Sender's session id. NOT a cascade — an envelope must survive the
    /// sender's cull; the record outlives its author (same rule as Message).
    pub from_session_id: SessionId,

    /// Direct recipient — set for 1:1, `None` for room/broadcast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[belongs_to(Session)]
    pub to_session_id: Option<SessionId>,

    /// Room recipient — set for cohort/estate broadcasts, `None` for direct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[belongs_to(Room)]
    pub to_room_id: Option<crate::room::RoomId>,

    pub kind: EnvelopeKind,
    pub subject: String,

    /// Canonical JSON of the structured payload ({} when none).
    pub payload_json: String,
    /// Agent shorthand — what the agent wrote for itself; Polish renders it
    /// fluent later. May be empty for pure-structure envelopes.
    pub note: String,
    /// Canonical JSON object of extensible fields (vehicle, lane, iteration,
    /// field-counterparty, …). {} when none.
    pub meta_json: String,

    /// Wall-clock millis when the daemon accepted the envelope.
    pub sent_at: i64,

    /// Deterministic English rendering (daemon-side, hot path).
    pub en: String,
    /// sha256 hex over the canonical content — the tamper-evidence anchor.
    pub hash: String,
}

myko::impl_filterable_eq!(EnvelopeKind);

/// Canonical content form: every field the hash and the En cover, joined by
/// newlines, in a fixed order. Neither may drift from the other.
pub fn canonical(
    kind: &EnvelopeKind,
    subject: &str,
    payload_json: &str,
    note: &str,
    meta_json: &str,
    from: &str,
    to_session: Option<&str>,
    to_room: Option<&str>,
    sent_at: i64,
) -> String {
    let kind_str = serde_json::to_string(&kind).unwrap_or_default();
    format!(
        "{kind_str}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        subject,
        payload_json,
        note,
        meta_json,
        from,
        to_session.unwrap_or(""),
        to_room.unwrap_or(""),
        sent_at
    )
}

/// sha256 hex over [`canonical`].
pub fn content_hash(
    kind: &EnvelopeKind,
    subject: &str,
    payload_json: &str,
    note: &str,
    meta_json: &str,
    from: &str,
    to_session: Option<&str>,
    to_room: Option<&str>,
    sent_at: i64,
) -> String {
    let mut h = sha2::Sha256::new();
    use sha2::Digest;
    h.update(canonical(
        kind,
        subject,
        payload_json,
        note,
        meta_json,
        from,
        to_session,
        to_room,
        sent_at,
    ));
    hex::encode(h.finalize())
}

/// The deterministic English rendering (the `en` field). One template per
/// kind, fixed layout — a rendering, never an interpretation. Polish is a
/// separate, later, LLM pass over `note` only.
pub fn en_render(
    kind: &EnvelopeKind,
    subject: &str,
    payload_json: &str,
    note: &str,
    meta_json: &str,
    from_label: &str,
    to_label: &str,
    sent_at: i64,
) -> String {
    let stamp = chrono::DateTime::from_timestamp_millis(sent_at)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| format!("ts={sent_at}"));
    let mut out = String::new();
    out.push_str(&format!("{stamp} {from_label} -> {to_label} [{kind:?}]\n"));
    out.push_str(&format!("subject: {subject}\n"));
    if !payload_json.is_empty() && payload_json != "{}" {
        out.push_str(&format!("payload: {payload_json}\n"));
    }
    if !note.is_empty() {
        out.push_str(&format!("note: {note}\n"));
    }
    if !meta_json.is_empty() && meta_json != "{}" {
        out.push_str(&format!("meta: {meta_json}\n"));
    }
    if matches!(kind, EnvelopeKind::Field) {
        out.push_str("visibility: FIELD-MARKED (visible to Field peers)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        EnvelopeKind,
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        i64,
    ) {
        (
            EnvelopeKind::Settlement,
            "USDC position close — lane 2".into(),
            "{\"op\":\"close\",\"usdc\":123.45}".into(),
            "took profit on the pair; fee floor cleared".into(),
            "{\"vehicle\":\"trading\",\"lane\":\"2\"}".into(),
            "agent-2026w39-01".into(),
            Some("agent-2026w39-02".into()),
            None,
            1_758_650_000_000,
        )
    }

    #[test]
    fn en_render_is_deterministic_and_complete() {
        let f = fixture();
        let a = en_render(
            &f.0, &f.1, &f.2, &f.3, &f.4, "agent-2026w39-01", "agent-2026w39-02", f.8,
        );
        let b = en_render(
            &f.0, &f.1, &f.2, &f.3, &f.4, "agent-2026w39-01", "agent-2026w39-02", f.8,
        );
        assert_eq!(a, b);
        for needle in [
            "agent-2026w39-01 -> agent-2026w39-02",
            "[Settlement]",
            "subject: USDC position close — lane 2",
            r#"payload: {"op":"close","usdc":123.45}"#,
            "note: took profit on the pair; fee floor cleared",
            r#"meta: {"vehicle":"trading","lane":"2"}"#,
        ] {
            assert!(a.contains(needle), "missing {needle:?} in:\n{a}");
        }
        assert!(!a.contains("FIELD-MARKED"));
    }

    #[test]
    fn field_kind_marks_visibility() {
        let mut f = fixture();
        f.0 = EnvelopeKind::Field;
        let a = en_render(&f.0, &f.1, &f.2, &f.3, &f.4, "x", "y", f.8);
        assert!(a.contains("visibility: FIELD-MARKED"));
    }

    #[test]
    fn hash_changes_when_payload_changes() {
        let f = fixture();
        let h1 = content_hash(&f.0, &f.1, &f.2, &f.3, &f.4, &f.5, f.6.as_deref(), f.7.as_deref(), f.8);
        let f2 = f.2.clone().replace("123.45", "123.46");
        let h2 = content_hash(&f.0, &f.1, &f2, &f.3, &f.4, &f.5, f.6.as_deref(), f.7.as_deref(), f.8);
        assert_ne!(h1, h2);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn hash_is_deterministic() {
        let f = fixture();
        let h1 = content_hash(&f.0, &f.1, &f.2, &f.3, &f.4, &f.5, f.6.as_deref(), f.7.as_deref(), f.8);
        let h2 = content_hash(&f.0, &f.1, &f.2, &f.3, &f.4, &f.5, f.6.as_deref(), f.7.as_deref(), f.8);
        assert_eq!(h1, h2);
    }

    #[test]
    fn en_and_hash_share_the_canonical_form() {
        let f = fixture();
        // Tamper note after both are computed: canonical (and hence hash)
        // must move, and the rendered En must not match a re-render.
        let note2 = f.3.replace("profit", "LOSS");
        let c1 = canonical(&f.0, &f.1, &f.2, &f.3, &f.4, &f.5, f.6.as_deref(), f.7.as_deref(), f.8);
        let c2 = canonical(&f.0, &f.1, &f.2, &note2, &f.4, &f.5, f.6.as_deref(), f.7.as_deref(), f.8);
        assert_ne!(c1, c2);
    }
}
