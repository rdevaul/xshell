//! What `//model` and `//think` offer to choose from. The list is the same
//! at the prompt ([`pick`]) and during a turn, where the live input shows
//! it (live.rs) and the choice waits for the next turn. Choosing sends the
//! command the person could have typed.

use crate::config::{ActiveModel, XshellConfig};
use crate::picker::{Item, Tone};
use std::sync::Mutex;
use xshell_core::{ControlCommand, InputRoute, ThinkLevel, classify_input};

/// Opens the form that adds a model.
pub(crate) const ADD_MODEL: &str = "//model add";

/// Which setting a list, or a command, is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Model,
    Think,
}

/// A list to choose from; the item at `start` is the one in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choices {
    pub(crate) kind: Kind,
    pub(crate) title: &'static str,
    pub(crate) hint: String,
    pub(crate) items: Vec<Item>,
    /// What choosing each item sends; `None` for the one in use.
    pub(crate) sends: Vec<Option<String>>,
    pub(crate) start: usize,
}

/// A model profile, as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Profile {
    name: String,
    model: String,
    detail: String,
}

/// The model in use, and how hard it thinks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Current {
    /// `None` for a model given on the command line.
    name: Option<String>,
    profile: Profile,
    think: Option<ThinkLevel>,
}

static PROFILES: Mutex<Vec<Profile>> = Mutex::new(Vec::new());
static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
/// The row the next list at the prompt starts on ([`open_at`]).
static START: Mutex<Option<usize>> = Mutex::new(None);

fn detail(provider: &str, base_url: &str) -> String {
    let host = base_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or("");
    if host.is_empty() {
        format!(" · {provider}")
    } else {
        format!(" · {provider} · {host}")
    }
}

/// The profiles to offer: at the start, and after one is added.
pub(crate) fn set_profiles(config: &XshellConfig) {
    let profiles = config
        .models
        .iter()
        .map(|(name, profile)| Profile {
            name: name.clone(),
            model: profile.model.clone(),
            detail: detail(
                profile.provider.as_str(),
                profile.base_url.as_deref().unwrap_or(""),
            ),
        })
        .collect();
    if let Ok(mut held) = PROFILES.lock() {
        *held = profiles;
    }
}

/// The model in use: before each prompt and each turn.
pub(crate) fn set_current(active: &ActiveModel) {
    let current = Current {
        name: active.profile_name.clone(),
        profile: Profile {
            name: crate::model::active_model_label(active).to_owned(),
            model: active.model.clone(),
            detail: detail(active.provider.as_str(), &active.base_url),
        },
        think: active.think,
    };
    if let Ok(mut held) = CURRENT.lock() {
        *held = Some(current);
    }
}

/// The list `kind` opens now.
pub(crate) fn list(kind: Kind) -> Choices {
    let current = CURRENT.lock().ok().and_then(|current| current.clone());
    match kind {
        Kind::Model => {
            let profiles = PROFILES
                .lock()
                .map(|profiles| profiles.clone())
                .unwrap_or_default();
            models(&profiles, current.as_ref())
        }
        Kind::Think => levels(current.and_then(|current| current.think)),
    }
}

fn in_use(item: Item) -> Item {
    Item {
        state: "current".into(),
        tone: Tone::Red,
        ..item
    }
}

/// The model in use first, with adding one above it, then the others.
fn models(profiles: &[Profile], current: Option<&Current>) -> Choices {
    let row = |profile: &Profile| Item {
        label: profile.name.clone(),
        bold: profile.model.clone(),
        detail: profile.detail.clone(),
        ..Item::default()
    };
    let mut items = vec![Item {
        label: "+ add a model".into(),
        ..Item::default()
    }];
    let mut sends = vec![Some(ADD_MODEL.to_owned())];
    if let Some(current) = current {
        items.push(in_use(row(&current.profile)));
        sends.push(None);
    }
    let used = current.and_then(|current| current.name.as_deref());
    for profile in profiles {
        if used == Some(profile.name.as_str()) {
            continue;
        }
        items.push(row(profile));
        // A profile may have the name of a subcommand.
        sends.push(Some(match profile.name.as_str() {
            "add" | "list" | "show" | "use" => format!("//model use {}", profile.name),
            name => format!("//model {name}"),
        }));
    }
    let start = 1.min(items.len() - 1);
    Choices {
        kind: Kind::Model,
        title: "models",
        hint: "switching starts a fresh conversation".into(),
        items,
        sends,
        start,
    }
}

fn levels(current: Option<ThinkLevel>) -> Choices {
    let mut items = Vec::new();
    let mut sends = Vec::new();
    if current.is_none() {
        items.push(in_use(Item {
            label: "default".into(),
            detail: "as the model does on its own".into(),
            ..Item::default()
        }));
        sends.push(None);
    }
    for level in ThinkLevel::ALL {
        let item = Item {
            label: level.as_str().into(),
            detail: match level {
                ThinkLevel::Off => "answers straight away",
                ThinkLevel::Low => "a little, for quick work",
                ThinkLevel::Medium => "for most work",
                ThinkLevel::High => "for hard problems",
                ThinkLevel::Xhigh => "the most, and the slowest",
            }
            .into(),
            ..Item::default()
        };
        if current == Some(level) {
            items.push(in_use(item));
            sends.push(None);
        } else {
            items.push(item);
            sends.push(Some(format!("//think {level}")));
        }
    }
    let start = sends.iter().position(Option::is_none).unwrap_or(0);
    Choices {
        kind: Kind::Think,
        title: "thinking",
        hint: "how hard the model thinks, from the next turn".into(),
        items,
        sends,
        start,
    }
}

/// The list `route` asks to open: a `//model` or `//think` that names
/// nothing to change to.
pub(crate) fn opened_by(route: &InputRoute) -> Option<Kind> {
    match route {
        InputRoute::Control(ControlCommand::Model(args))
            if args.is_empty() || *args == ["list"] =>
        {
            Some(Kind::Model)
        }
        InputRoute::Control(ControlCommand::Think(args)) if args.is_empty() => Some(Kind::Think),
        _ => None,
    }
}

/// The list `text` asks to open.
pub(crate) fn opens(text: &str) -> Option<Kind> {
    opened_by(&classify_input(text))
}

/// The setting `text` changes, or opens the list for.
pub(crate) fn setting(text: &str) -> Option<Kind> {
    match classify_input(text) {
        InputRoute::Control(ControlCommand::Model(args)) if args != ["show"] => Some(Kind::Model),
        InputRoute::Control(ControlCommand::Think(_)) => Some(Kind::Think),
        _ => None,
    }
}

/// The command that opens `kind`'s list.
pub(crate) fn command(kind: Kind) -> &'static str {
    match kind {
        Kind::Model => "//model",
        Kind::Think => "//think",
    }
}

/// Whether two commands ask for the same thing.
pub(crate) fn same(one: &str, other: &str) -> bool {
    classify_input(one) == classify_input(other)
}

/// Start the next list at the prompt on row `chosen`: it was open when a
/// turn ended.
pub(crate) fn open_at(chosen: usize) {
    if let Ok(mut start) = START.lock() {
        *start = Some(chosen);
    }
}

/// Let the person choose at the prompt. `None` when they close the list or
/// choose what is already in use.
pub(crate) fn pick(kind: Kind) -> Option<InputRoute> {
    let choices = list(kind);
    let start = START
        .lock()
        .ok()
        .and_then(|mut start| start.take())
        .filter(|start| *start < choices.items.len())
        .unwrap_or(choices.start);
    let chosen = crate::picker::pick(choices.title, &choices.hint, &choices.items, start)?;
    choices.sends[chosen].as_deref().map(classify_input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str) -> Profile {
        Profile {
            name: name.into(),
            model: format!("{name}-model"),
            detail: detail("openai", "http://box:8000/v1"),
        }
    }

    fn labels(choices: &Choices) -> Vec<&str> {
        choices.items.iter().map(|item| &*item.label).collect()
    }

    #[test]
    fn the_model_in_use_is_first_with_adding_one_above_it() {
        let profiles = ["alpha", "beta", "gamma"].map(profile);
        let current = Current {
            name: Some("beta".into()),
            profile: profile("beta"),
            think: None,
        };
        let choices = models(&profiles, Some(&current));
        assert_eq!(
            labels(&choices),
            ["+ add a model", "beta", "alpha", "gamma"]
        );
        assert_eq!(choices.start, 1);
        assert_eq!(choices.items[1].state, "current");
        assert_eq!(choices.items[2].detail, " · openai · box:8000");
        assert_eq!(
            choices.sends,
            [
                Some(ADD_MODEL.into()),
                None,
                Some("//model alpha".into()),
                Some("//model gamma".into())
            ]
        );
    }

    #[test]
    fn a_model_from_the_command_line_is_listed_too() {
        let current = Current {
            name: None,
            profile: profile("typed"),
            think: None,
        };
        // Even with a profile of the same name, which is another model.
        let choices = models(&[profile("typed")], Some(&current));
        assert_eq!(labels(&choices), ["+ add a model", "typed", "typed"]);
        assert_eq!(choices.sends[1], None);
        // With nothing configured at all, there is still a way to add one.
        assert_eq!(labels(&models(&[], None)), ["+ add a model"]);
    }

    #[test]
    fn a_profile_named_like_a_subcommand_can_be_chosen() {
        let choices = models(&[profile("add")], None);
        assert_eq!(choices.sends[1].as_deref(), Some("//model use add"));
    }

    #[test]
    fn the_thinking_list_starts_on_the_level_in_use() {
        let choices = levels(Some(ThinkLevel::High));
        assert_eq!(labels(&choices), ["off", "low", "medium", "high", "xhigh"]);
        assert_eq!((choices.start, &choices.sends[3]), (3, &None));
        assert_eq!(choices.sends[0].as_deref(), Some("//think off"));
        // Nothing set: the model's default is what is in use.
        let choices = levels(None);
        assert_eq!((labels(&choices)[0], choices.start), ("default", 0));
    }

    #[test]
    fn both_spellings_open_the_same_list() {
        for text in ["//model", "//models", "//model list", " //models list "] {
            assert_eq!(opens(text), Some(Kind::Model), "{text}");
        }
        assert_eq!(opens("//think"), Some(Kind::Think));
        assert_eq!(opens("//thinking"), Some(Kind::Think));
        for text in ["//model show", "//think high", "//sessions", "hello"] {
            assert_eq!(opens(text), None, "{text}");
        }
        assert_eq!(setting("//models alpha"), Some(Kind::Model));
        assert_eq!(setting("//thinking high"), Some(Kind::Think));
        assert_eq!(setting("//model show"), None);
        assert_eq!(setting("//sessions"), None);
    }
}
