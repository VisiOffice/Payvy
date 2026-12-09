//! The organization itself: its name, shown in the app and in sign-in emails.

use payvy_store as store;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{CommandError, Cx};

/// Longest name, in characters.
const NAME_MAX: usize = 100;

pub async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    // What the company's plan includes, so the app can say so before a
    // command is refused. The server still checks on every command.
    let stored = if cx.hosted {
        store::entitlement(&mut cx.tx, cx.org).await?
    } else {
        None
    };
    let mut plan = crate::entitlements::view(cx.hosted, stored.as_ref());
    // A company reading with its own model key has Payvy's reader whatever
    // the plan says.
    if store::reader_key(&mut cx.tx, cx.org).await?.is_some() {
        plan["reader"] = json!(true);
        plan["own_reader_key"] = json!(true);
    }
    Ok(json!({
        "organization": cx.company,
        "plan": plan,
        "today": cx.today(),
        "office_converter_available": cx.office_converter.is_some(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    name: String,
}

/// Trimmed, not empty, at most NAME_MAX characters, no control characters.
pub(crate) fn valid_name(name: &str) -> Result<String, CommandError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CommandError::Invalid("name can't be empty".into()));
    }
    if name.chars().count() > NAME_MAX {
        return Err(CommandError::Invalid(format!(
            "name can be at most {NAME_MAX} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(CommandError::Invalid(
            "name can't contain line breaks or control characters".into(),
        ));
    }
    Ok(name.to_owned())
}

pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let name = valid_name(&input.name)?;
    if cx.company.name == name {
        return Err(CommandError::Conflict(format!(
            "the organization is already named {name}"
        )));
    }
    let org = store::rename_organization(&mut cx.tx, cx.org, &name).await?;
    cx.emit(
        "org.renamed",
        org.id,
        json!({ "from": cx.company.name, "to": org.name }),
    )
    .await?;
    Ok(json!({ "organization": org }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTimeZone {
    #[serde(deserialize_with = "payvy_domain::calendar::deserialize_zone")]
    time_zone: payvy_domain::calendar::Tz,
}

pub async fn set_time_zone(cx: &mut Cx<'_>, input: SetTimeZone) -> Result<Value, CommandError> {
    let zone = input.time_zone;
    let previous = cx.company.time_zone;
    if previous == zone {
        return Err(CommandError::Conflict(format!(
            "the company's time zone is already {zone}"
        )));
    }
    store::set_organization_time_zone(&mut cx.tx, cx.org, zone.name()).await?;
    cx.company.time_zone = zone;
    cx.emit(
        "org.time_zone_changed",
        cx.org,
        json!({ "from": previous, "to": zone.name() }),
    )
    .await?;
    get(cx).await
}

#[cfg(test)]
mod tests {
    use super::valid_name;

    #[test]
    fn names() {
        assert_eq!(valid_name("  Acme Co  ").unwrap(), "Acme Co");
        assert!(valid_name("   ").is_err());
        assert!(valid_name("Acme\nCo").is_err());
        assert!(valid_name(&"é".repeat(100)).is_ok());
        assert!(valid_name(&"a".repeat(101)).is_err());
    }
}
