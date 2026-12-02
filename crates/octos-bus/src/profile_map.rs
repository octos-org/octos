//! #1506 — explicit chat/channel/guild → `target_profile_id` routing maps.
//!
//! Channel entries declare these in their `settings`:
//!
//! ```json
//! { "chat_profile_map":  { "<chat_id>":   "<profile_id>" },
//!   "guild_profile_map": { "<guild_id>":  "<profile_id>" } }
//! ```
//!
//! `guild_profile_map` is Discord-only (a fallback when the channel itself
//! has no explicit entry). A chat hit always wins over a guild hit; no hit
//! means no `target_profile_id` is stamped and the legacy single-profile
//! routing applies unchanged. Empty or malformed ids are a CONFIG error at
//! parse time; a well-formed but unknown profile id is refused per message
//! at dispatch time (`profile_route_explicit`), so a mapped message can
//! never silently land on the wrong (default) profile.
//!
//! The maps live in each channel entry's own settings, so the same chat id
//! on two bot instances can route to two different profiles.

use std::collections::HashMap;

/// Parsed, validated routing maps for one channel entry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatProfileMap {
    chat: HashMap<String, String>,
    guild: HashMap<String, String>,
}

impl ChatProfileMap {
    /// Parse `chat_profile_map` / `guild_profile_map` out of a channel
    /// entry's settings. Absent keys yield an empty map (legacy behavior).
    /// Any malformed shape — non-object, non-string values, empty or
    /// whitespace-only ids — is an explicit config error naming the key.
    pub fn from_settings(settings: &serde_json::Value) -> Result<Self, String> {
        Ok(Self {
            chat: parse_map(settings, "chat_profile_map")?,
            guild: parse_map(settings, "guild_profile_map")?,
        })
    }

    /// True when neither map has any entry: routing is fully legacy, and
    /// callers can skip ALL routing work (including Discord's thread-parent
    /// channel lookup, which is an HTTP round-trip without a cache).
    pub fn is_empty(&self) -> bool {
        self.chat.is_empty() && self.guild.is_empty()
    }

    /// True when any chat/channel entry exists. Only these entries make
    /// Discord's thread-parent lookup load-bearing: a guild-only map never
    /// consults the parent, so the lookup can be skipped (and its failure
    /// need not refuse the message).
    pub fn has_chat_entries(&self) -> bool {
        !self.chat.is_empty()
    }

    /// Resolve the explicit profile for an inbound message: an exact
    /// chat/channel id match wins; otherwise (Discord) the guild map is
    /// consulted. `None` means "no explicit route" — never a default.
    pub fn route(&self, chat_id: &str, guild_id: Option<&str>) -> Option<&str> {
        if let Some(profile) = self.chat.get(chat_id) {
            return Some(profile.as_str());
        }
        guild_id
            .and_then(|id| self.guild.get(id))
            .map(String::as_str)
    }

    /// Discord thread-aware resolution: a message inside a thread carries
    /// the THREAD's channel id, not its parent channel's. Try the thread id
    /// first, then the parent channel id, then the guild fallback — a thread
    /// under a mapped channel must not silently fall through to the guild or
    /// default profile (forum channels are ALL threads, so without the parent
    /// hop a mapped forum channel never matched).
    pub fn route_with_parent(
        &self,
        chat_id: &str,
        parent_id: Option<&str>,
        guild_id: Option<&str>,
    ) -> Option<&str> {
        if let Some(profile) = self.chat.get(chat_id) {
            return Some(profile.as_str());
        }
        if let Some(profile) = parent_id.and_then(|id| self.chat.get(id)) {
            return Some(profile.as_str());
        }
        guild_id
            .and_then(|id| self.guild.get(id))
            .map(String::as_str)
    }
}

fn parse_map(settings: &serde_json::Value, key: &str) -> Result<HashMap<String, String>, String> {
    let Some(value) = settings.get(key) else {
        return Ok(HashMap::new());
    };
    if value.is_null() {
        return Ok(HashMap::new());
    }
    let object = value
        .as_object()
        .ok_or_else(|| format!("{key} must be an object of <id>: <profile_id>"))?;
    let mut map = HashMap::new();
    for (id, profile) in object {
        let profile = profile
            .as_str()
            .ok_or_else(|| format!("{key}[{id:?}] must be a profile id string, got {profile}"))?;
        if id.trim().is_empty() {
            return Err(format!("{key} contains an empty chat/guild id"));
        }
        if profile.trim().is_empty() {
            return Err(format!("{key}[{id:?}] must not be an empty profile id"));
        }
        // #1506 review — surface likely typos: Telegram/Discord ids are
        // numeric (Telegram adds a leading `-`/`-100`). A non-numeric key
        // can never match a real chat and would silently use the default
        // profile; warn at startup rather than refusing (a future id
        // format must not hard-fail the channel).
        if !id.chars().all(|c| c.is_ascii_digit() || c == '-') {
            tracing::warn!(
                key,
                id = %id,
                "chat/guild id in a profile map is not numeric and can never match;                  this entry is inert (the chat will use the default route)"
            );
        }
        map.insert(id.clone(), profile.to_owned());
    }
    Ok(map)
}
