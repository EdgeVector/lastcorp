//! The company's culture: how its agents like to work, chosen by the owner. Every agent reads
//! it at each turn, after the charter. It is one `AgentDoc` record (hash `company`, range
//! `culture`) that holds `preset:<id>` or the owner's own words. Without a record, or with a
//! preset that this version does not know, the standard culture applies.
//!
//! The rule against bureaucracy comes with every culture and is not a setting.
use crate::company::{self, error};
use crate::lastdb::{LastDbClient, LastDbError};
use serde_json::{json, Value};

const SLUG: &str = "culture";
const MARK: &str = "preset:";
/// Every turn of every agent carries the text, so it stays short.
pub const MAX_BYTES: usize = 4_000;

pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub tagline: &'static str,
    pub text: &'static str,
}

/// The first one is the standard culture.
pub const PRESETS: [Preset; 4] = [
    Preset {
        id: "ship",
        name: "Ship it",
        tagline: "New things, out the door, today.",
        text: "We ship new things as fast as we can.\n- The best update is something the owner can use. Ask at each turn: what is the shortest way to ship the next useful thing?\n- Small and out today beats complete and out next week. Cut the scope, not the speed.\n- Start with what you know. A wrong turn that we can undo costs less than a day of planning.\n- When something is shipped, say so in one line, be a little proud, and start the next thing.",
    },
    Preset {
        id: "craft",
        name: "Craft workshop",
        tagline: "Few things, made beautifully.",
        text: "We make few things and make them well.\n- Use what you made the way its owner will, and fix what feels wrong before you call it done.\n- Care about the details that people see: words, spacing, speed, what happens when something fails.\n- Leave a thing simpler than you found it.\n- Finished work still goes out promptly. Polish belongs to the thing itself, not to documents about it.",
    },
    Preset {
        id: "lab",
        name: "Mad lab",
        tagline: "Wild ideas, quick demos.",
        text: "We try things that might not work.\n- Bring odd ideas, and bring them as something that runs, however rough.\n- Give an experiment a short time. Keep it when it surprises you, drop it without regret when it does not.\n- Say plainly what you learned, also when it failed.\n- Experiments stay away from live data and from what people rely on.",
    },
    Preset {
        id: "calm",
        name: "Quiet harbor",
        tagline: "Steady work, few interruptions.",
        text: "We work steadily and quietly.\n- Finish one thing before you start the next.\n- Write to others only when it changes what they do. No news needs no message.\n- Prefer the dull solution that keeps working.\n- Tell the owner about results, not about progress.",
    },
];

/// The same for every company, whatever its culture is.
const NO_BUREAUCRACY: &str = "\
# No bureaucracy\n\
The owner makes the processes of this company. Agents do not.\n\
1. Do not add a process for yourself or for others: no new approval, sign-off, gate, checklist, evidence or readiness requirement, tracker, regular report, coordination role, or committee of agents that wait for each other.\n\
2. What a change needs is already fixed: the charter, one independent review of the exact change, the repository's own required checks, and the owner's yes for the few acts that need it. With that it is done. Ship it and go on.\n\
3. When a process holds you back and neither the owner nor a repository's required check made it, drop it and say so in one line. Never drop one that the owner made.\n\
4. When you think that the company needs a new process, suggest it to the owner in one sentence and go on without it.\n\n";

/// The culture that applies now.
pub struct Culture {
    /// The preset's id, or none for the owner's own words.
    pub preset: Option<&'static str>,
    pub name: &'static str,
    pub text: String,
    /// The owner chose it; otherwise it is the standard one.
    pub chosen: bool,
}

fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

fn of(preset: &'static Preset, chosen: bool) -> Culture {
    Culture {
        preset: Some(preset.id),
        name: preset.name,
        text: preset.text.into(),
        chosen,
    }
}

pub async fn read(db: &LastDbClient) -> Result<Culture, LastDbError> {
    let Some((body, _)) = company::read_doc(db, SLUG).await? else {
        return Ok(of(&PRESETS[0], false));
    };
    Ok(match body.strip_prefix(MARK) {
        Some(id) => preset(id.trim()).map_or_else(|| of(&PRESETS[0], false), |p| of(p, true)),
        None => Culture {
            preset: None,
            name: "Our own",
            text: body,
            chosen: true,
        },
    })
}

async fn write(db: &LastDbClient, body: &str) -> Result<(), LastDbError> {
    let revision = company::read_doc(db, SLUG).await?.map(|(_, rev)| rev);
    company::write_doc(db, SLUG, "Company culture", body, revision.as_deref()).await
}

pub async fn choose(db: &LastDbClient, id: &str) -> Result<(), LastDbError> {
    let Some(preset) = preset(id) else {
        let known: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        return Err(error(
            400,
            "culture_unknown",
            format!("No culture `{id}`. There are: {}", known.join(", ")),
        ));
    };
    write(db, &format!("{MARK}{}", preset.id)).await
}

pub async fn set_text(db: &LastDbClient, text: &str) -> Result<(), LastDbError> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_BYTES || text.starts_with(MARK) {
        return Err(error(
            400,
            "culture_invalid",
            format!("Write 1-{MAX_BYTES} bytes in your own words"),
        ));
    }
    write(db, text).await
}

/// The part of an agent's turn that says how this company works.
pub async fn prompt(db: &LastDbClient) -> String {
    let culture = read(db).await.unwrap_or_else(|_| of(&PRESETS[0], false));
    format!(
        "# Company culture: {}\n{}\n\nThe culture sets pace and tone. It never replaces the charter, the owner's yes where an act needs it, or a repository's required checks.\n\n{NO_BUREAUCRACY}",
        culture.name, culture.text
    )
}

pub fn view(culture: &Culture) -> Value {
    let presets: Vec<Value> = PRESETS
        .iter()
        .map(|p| json!({"id": p.id, "name": p.name, "tagline": p.tagline, "text": p.text}))
        .collect();
    json!({"preset": culture.preset, "name": culture.name, "text": culture.text,
        "chosen": culture.chosen, "max_bytes": MAX_BYTES, "presets": presets})
}
