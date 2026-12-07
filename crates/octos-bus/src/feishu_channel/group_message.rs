/// Read an original group message after the callback signature and application
/// have been verified. A platform-issued mention and its whole placeholder
/// must both point to this bot.
pub fn feishu_group_mention(
    event: &serde_json::Value,
    app_id: &str,
    bot_open_id: &str,
) -> Option<(String, crate::im_group_message::GroupMessage)> {
    use crate::im_group_message::GroupMessage;
    let header = &event["header"];
    let sender = &event["event"]["sender"];
    let message = &event["event"]["message"];
    if header["event_type"] != "im.message.receive_v1"
        || header["app_id"] != app_id
        || message["chat_type"] != "group"
        || message["message_type"] != "text"
        || sender["sender_type"] != "user"
        || !provider_id(bot_open_id, "ou_")
    {
        return None;
    }
    let tenant = header["tenant_key"]
        .as_str()
        .filter(|id| provider_id(id, ""))?;
    if sender["tenant_key"] != tenant {
        return None;
    }
    let sender_id = sender["sender_id"]["open_id"]
        .as_str()
        .filter(|id| *id != bot_open_id && provider_id(id, "ou_"))?;
    let group_id = message["chat_id"]
        .as_str()
        .filter(|id| provider_id(id, "oc_"))?;
    let message_id = message["message_id"]
        .as_str()
        .filter(|id| provider_id(id, "om_"))?;
    let created = message["create_time"].as_str()?;
    if message["update_time"]
        .as_str()
        .is_some_and(|updated| updated != created)
    {
        return None;
    }
    let sent_at = chrono::DateTime::from_timestamp_millis(created.parse().ok()?)?;
    let topic_id = match &message["thread_id"] {
        serde_json::Value::Null => None,
        value => Some(value.as_str().filter(|id| provider_id(id, ""))?.to_owned()),
    };
    let content: serde_json::Value = serde_json::from_str(message["content"].as_str()?).ok()?;
    let text = content["text"].as_str()?;
    let mentions = message["mentions"].as_array()?;
    let mention = mentions.iter().find_map(|mention| {
        if mention["id"]["open_id"] != bot_open_id || mention["tenant_key"] != tenant {
            return None;
        }
        let key = mention["key"].as_str()?;
        let digits = key.strip_prefix("@_user_")?;
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.match_indices(key)
            .find(|(index, _)| {
                let after = index + key.len();
                let identifier_byte = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
                !index
                    .checked_sub(1)
                    .and_then(|before| text.as_bytes().get(before))
                    .is_some_and(identifier_byte)
                    && !text.as_bytes().get(after).is_some_and(identifier_byte)
            })
            .map(|(index, _)| index..index + key.len())
    })?;
    let mut prompt = text.to_owned();
    prompt.replace_range(mention, "");
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return None;
    }
    Some((
        tenant.to_owned(),
        GroupMessage {
            group_id: group_id.to_owned(),
            group_label: None,
            sender_id: sender_id.to_owned(),
            message_id: message_id.to_owned(),
            topic_id,
            sent_at,
            text: prompt.to_owned(),
        },
    ))
}

pub(super) fn provider_id(id: &str, prefix: &str) -> bool {
    id.len() <= 256
        && id.strip_prefix(prefix).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}
