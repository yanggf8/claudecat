//! `fleet sessions edit`: change some fields of one session row and leave the rest as they are.
//! `set` replaces the whole row, so a field nobody typed again is lost; here a field that is not
//! given is kept. The change is shown first, and written only with `--apply`.

use std::collections::BTreeSet;
use std::io::Write;

use crate::fleet_allow::Allow;
use crate::fleet_cmd::{
    allow, fail, flagship_taken, home, host_arg, now, refuse_session_filters, with_store,
};
use crate::fleet_sessions::{
    check_key, check_row, parse_env, printable, shown_env, validate, Membership, SessionRow, Start,
    CANNOT_BE_READ,
};

/// A field that a row may be without, for `--clear`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Clearable {
    Window,
    Nudge,
    Notify,
    WakeOn,
    Group,
    AibAlias,
    Squad,
}

/// The fields to change; what is `None`, empty or false is not touched.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct Changes {
    /// Working directory, as given (`~/` allowed)
    #[arg(long)]
    pub dir: Option<String>,
    /// Conversation name
    #[arg(long)]
    pub name: Option<String>,
    /// tmux window to type in
    #[arg(long)]
    pub window: Option<String>,
    /// continue, new or resume
    #[arg(long, value_enum)]
    pub start: Option<Start>,
    /// Program started in the pane
    #[arg(long)]
    pub launcher: Option<String>,
    /// The model: short for `--arg --model <MODEL>`
    #[arg(long)]
    pub model: Option<String>,
    /// Give one flag of the launcher this value, added when the row has not got the flag; repeat for each flag
    #[arg(long = "arg", num_args = 2, value_names = ["FLAG", "VALUE"], action = clap::ArgAction::Append, allow_hyphen_values = true)]
    pub args: Vec<String>,
    /// Take one flag of the launcher away with its value; repeat for each
    #[arg(long, value_name = "FLAG", allow_hyphen_values = true)]
    pub rm_arg: Vec<String>,
    /// Give one environment variable this value, the others are kept; repeat for each
    #[arg(long, value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// Take one environment variable away; repeat for each
    #[arg(long, value_name = "KEY")]
    pub rm_env: Vec<String>,
    /// The line typed to wake the session
    #[arg(long, allow_hyphen_values = true)]
    pub nudge: Option<String>,
    /// Where the host tells that it could not wake the session
    #[arg(long, value_name = "aib:BOARD:TO")]
    pub notify: Option<String>,
    /// The board whose new messages addressed to the row wake its idle claude
    #[arg(long, value_name = "aib:BOARD:TO")]
    pub wake_on: Option<String>,
    /// The repo group the session also answers to on aib
    #[arg(long, value_name = "NAME")]
    pub group: Option<String>,
    /// The further aib names, in place of all the row has; repeat for each
    #[arg(long = "aib-alias", value_name = "NAME")]
    pub aib_aliases: Vec<String>,
    /// Start the session only when there is something for it, and let it be closed once it is done
    #[arg(long, conflicts_with = "always_on")]
    pub on_demand: bool,
    /// Keep the session running, as a row without --on-demand is
    #[arg(long)]
    pub always_on: bool,
    /// Start the session again from now on
    #[arg(long, conflicts_with = "disable")]
    pub enable: bool,
    /// Keep the row but do not start the session
    #[arg(long)]
    pub disable: bool,
    /// The squad the session sails in; moved to another squad, a flagship is a member there unless --flagship is given
    #[arg(long, value_parser = crate::fleet_sessions::parse_squad)]
    pub squad: Option<String>,
    /// Make the row its squad's flagship
    #[arg(long, conflicts_with = "no_flagship")]
    pub flagship: bool,
    /// Make the row a member of its squad
    #[arg(long)]
    pub no_flagship: bool,
    /// Leave this field empty; repeat for each
    #[arg(long, value_enum, value_name = "FIELD")]
    pub clear: Vec<Clearable>,
    /// Write the change; without it the change is only shown
    #[arg(long)]
    pub apply: bool,
}

/// `row` with the changes of `edit`, and whether it is then its squad's flagship.
fn edited(row: &SessionRow, flagship: bool, edit: &Changes) -> Result<(SessionRow, bool), String> {
    let mut to = row.clone();
    if let Some(dir) = &edit.dir {
        to.dir.clone_from(dir);
    }
    if let Some(name) = &edit.name {
        to.name.clone_from(name);
    }
    if let Some(start) = edit.start {
        to.start = start;
    }
    if let Some(launcher) = &edit.launcher {
        to.launcher.clone_from(launcher);
    }
    edit_args(&mut to.args, edit)?;
    let given = parse_env(&edit.env)?;
    for key in &edit.rm_env {
        if given.contains_key(key) {
            return Err(format!(
                "env key `{}` is both given and removed",
                printable(key)
            ));
        }
        if to.env.remove(key).is_none() {
            return Err(format!("the row has no env key `{}`", printable(key)));
        }
    }
    to.env.extend(given);
    let clears = |field| edit.clear.contains(&field);
    let optional = |field, flag: &str, given: &Option<String>, at: &mut Option<String>| {
        match (given, clears(field)) {
            (Some(_), true) => return Err(format!("{flag} is both given and cleared")),
            (Some(value), false) => *at = Some(value.clone()),
            (None, true) => *at = None,
            (None, false) => {}
        }
        Ok(())
    };
    optional(Clearable::Window, "--window", &edit.window, &mut to.window)?;
    optional(Clearable::Nudge, "--nudge", &edit.nudge, &mut to.nudge)?;
    optional(Clearable::Notify, "--notify", &edit.notify, &mut to.notify)?;
    optional(
        Clearable::WakeOn,
        "--wake-on",
        &edit.wake_on,
        &mut to.wake_on,
    )?;
    optional(Clearable::Group, "--group", &edit.group, &mut to.group)?;
    optional(Clearable::Squad, "--squad", &edit.squad, &mut to.squad)?;
    match (edit.aib_aliases.is_empty(), clears(Clearable::AibAlias)) {
        (false, true) => return Err("--aib-alias is both given and cleared".into()),
        (false, false) => to.aib_aliases.clone_from(&edit.aib_aliases),
        (true, true) => to.aib_aliases.clear(),
        (true, false) => {}
    }
    if edit.on_demand || edit.always_on {
        to.on_demand = edit.on_demand;
    }
    if edit.enable || edit.disable {
        to.enabled = edit.enable;
    }
    if edit.flagship && to.squad.is_none() {
        return Err("--flagship needs a squad: the row is in none, give --squad".into());
    }
    let flagship = edit.flagship
        || (flagship && !edit.no_flagship && to.squad.is_some() && to.squad == row.squad);
    Ok((to, flagship))
}

/// The flags of `args` as `edit` leaves them, in their order, a flag the row has not got at the
/// end. A flag the row has twice is refused: which of the two is meant is not known.
fn edit_args(args: &mut Vec<String>, edit: &Changes) -> Result<(), String> {
    let mut given: Vec<(&str, &str)> = edit
        .args
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (p[0].as_str(), p[1].as_str()))
        .collect();
    if let Some(model) = &edit.model {
        given.push(("--model", model));
    }
    let mut named = BTreeSet::new();
    let removed = edit.rm_arg.iter().map(|flag| (flag.as_str(), None));
    let set = given.into_iter().map(|(flag, value)| (flag, Some(value)));
    for (flag, value) in removed.chain(set) {
        let shown = printable(flag);
        if !named.insert(flag) {
            return Err(format!("the flag {shown} is named twice"));
        }
        let at: Vec<usize> = (0..args.len())
            .step_by(2)
            .filter(|i| args[*i] == flag)
            .collect();
        match (at.as_slice(), value) {
            ([], Some(value)) => args.extend([flag.to_owned(), value.to_owned()]),
            ([], None) => return Err(format!("the row has no flag {shown}")),
            ([i], Some(value)) => {
                if let Some(old) = args.get_mut(i + 1) {
                    value.clone_into(old);
                }
            }
            ([i], None) => {
                args.drain(*i..(i + 2).min(args.len()));
            }
            _ => {
                return Err(format!(
                    "the row has the flag {shown} {} times; give the whole row with `set`",
                    at.len()
                ))
            }
        }
    }
    Ok(())
}

/// The fields that differ, as shown: name, before, after. An env value is masked as in the listing.
fn changes(
    from: (&SessionRow, bool),
    to: (&SessionRow, bool),
) -> Vec<(&'static str, String, String)> {
    let text = |v: &str| format!("'{}'", printable(v));
    let optional = |v: &Option<String>| v.as_deref().map_or_else(|| "-".to_owned(), text);
    let list = |v: &[String]| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
    let fields = |(r, flagship): (&SessionRow, bool)| {
        [
            ("dir", text(&r.dir)),
            ("name", text(&r.name)),
            ("window", optional(&r.window)),
            ("start", r.start.as_str().to_owned()),
            ("launcher", text(&r.launcher)),
            ("args", list(&r.args)),
            (
                "env",
                serde_json::to_string(&shown_env(&r.env)).unwrap_or_else(|_| "{}".into()),
            ),
            ("nudge", optional(&r.nudge)),
            ("notify", optional(&r.notify)),
            ("wake_on", optional(&r.wake_on)),
            ("group", optional(&r.group)),
            ("aib_aliases", list(&r.aib_aliases)),
            ("on_demand", u8::from(r.on_demand).to_string()),
            ("enabled", u8::from(r.enabled).to_string()),
            ("squad", optional(&r.squad)),
            ("flagship", u8::from(flagship).to_string()),
        ]
    };
    let mut out: Vec<_> = fields(from)
        .into_iter()
        .zip(fields(to))
        .filter(|(a, b)| a.1 != b.1)
        .map(|((what, a), (_, b))| (what, a, b))
        .collect();
    // Two values that are masked alike still differ: said by their keys.
    let (before, after) = (&from.0.env, &to.0.env);
    let (masked_before, masked_after) = (shown_env(before), shown_env(after));
    let hidden: Vec<String> = after
        .iter()
        .filter(|(key, value)| {
            before.get(*key).is_some_and(|old| old != *value)
                && masked_before.get(*key) == masked_after.get(*key)
        })
        .map(|(key, _)| printable(key))
        .collect();
    if !hidden.is_empty() {
        out.push((
            "env, not shown",
            "a value".to_owned(),
            format!("another value ({})", hidden.join(", ")),
        ));
    }
    out
}

/// Whether the row starts its session otherwise than before.
fn starts_otherwise(from: &SessionRow, to: &SessionRow) -> bool {
    (
        &from.dir,
        &from.name,
        from.start,
        &from.launcher,
        &from.args,
        &from.env,
        &from.group,
        &from.aib_aliases,
        from.on_demand,
    ) != (
        &to.dir,
        &to.name,
        to.start,
        &to.launcher,
        &to.args,
        &to.env,
        &to.group,
        &to.aib_aliases,
        to.on_demand,
    )
}

/// Change the given fields of one row. Shown only, unless `--apply`.
pub fn sessions_edit(
    filter: Option<&str>,
    squad_filter: Option<&str>,
    host: &str,
    session: &str,
    edit: &Changes,
) -> i32 {
    if let Some(code) = refuse_session_filters("edit", filter, squad_filter) {
        return code;
    }
    match edit_row(host, session, edit) {
        Ok(()) => 0,
        Err(e) => fail(&e),
    }
}

fn edit_row(host: &str, session: &str, edit: &Changes) -> Result<(), String> {
    const WHAT: &str = "sessions edit";
    let said = |e: String| format!("fleet {WHAT}: {e}");
    let host = check_key("SESSION", session)
        .and_then(|()| host_arg(host))
        .map_err(said)?;
    let home = home().map_err(said)?;
    let (rows, _, _) = with_store(WHAT, |s| {
        s.list_sessions(Some(&host), &Allow::default(), &home, None)
    })?;
    let listed = rows
        .iter()
        .find(|r| r.session == session)
        .ok_or_else(|| said(format!("no session {session} on host {host}")))?;
    // A field that could not be read would be written back as if it had been empty.
    let unread = listed
        .reason
        .as_deref()
        .is_some_and(|why| why.starts_with(CANNOT_BE_READ));
    if listed.squad_unread {
        return Err(said(
            "the row is not edited: its squad or flagship cannot be read; give it again whole with `set`".into(),
        ));
    }
    let whole = listed.unchecked_row().filter(|_| !unread);
    let from = whole.ok_or_else(|| {
        said(format!(
            "the row is not edited: {}; give it again whole with `set`",
            listed.reason.as_deref().unwrap_or("a field is missing")
        ))
    })?;
    let (mut to, flagship) = edited(&from, listed.flagship, edit).map_err(said)?;
    to.updated_at = now();
    check_row(&to).map_err(said)?;
    let changed = changes((&from, listed.flagship), (&to, flagship));
    let row = format!("{} {}", printable(&host), printable(session));
    if changed.is_empty() {
        println!("no change: {row}");
        return Ok(());
    }
    if to.dir != from.dir {
        if let Some(other) = with_store(WHAT, |s| s.dir_in_use(&to, &home))? {
            return Err(said(format!(
                "dir `{}` on host {host} is already session `{other}`'s directory (one row per host and directory)",
                to.dir
            )));
        }
    }
    let new_flagship = flagship && !(listed.flagship && to.squad == from.squad);
    if let (true, Some(squad)) = (new_flagship, &to.squad) {
        let (found, doubled) = with_store(WHAT, |s| s.flagship_of(squad, &host, session))?;
        if !doubled.is_empty() {
            return Err(said(crate::fleet_sessions::doubled_flagships(&doubled)));
        }
        if let Some((h, s)) = found {
            return Err(flagship_taken(WHAT, squad, &h, &s));
        }
    }
    println!(
        "{}: {row}",
        if edit.apply { "change" } else { "would change" }
    );
    for (what, a, b) in &changed {
        println!("  {what}: {a} -> {b}");
    }
    let started = starts_otherwise(&from, &to);
    if started {
        if crate::host::resolve_host().as_deref() == Some(host.as_str()) {
            // Told, not refused: the allowlist may be what is changed next.
            if let Err(e) = allow(&home).and_then(|allow| validate(&to, &allow, &home)) {
                let _ = writeln!(
                    std::io::stderr(),
                    "fleet {WHAT}: warning: this machine would not start the row: {e}"
                );
            }
        } else {
            println!("not checked: whether {host} would start it (its allowlist is there); once saved, `claudecat fleet ensure --dry-run` on that machine tells");
        }
    }
    if !edit.apply {
        println!("nothing is written; give --apply to write it");
        return Ok(());
    }
    let membership = Membership {
        squad: to.squad.clone(),
        flagship,
    };
    if !with_store(WHAT, |s| {
        s.update_session(&to, &membership, &from.updated_at)
    })? {
        return Err(said(format!(
            "{row} was changed or removed meanwhile; nothing is written, look at it again"
        )));
    }
    println!("saved: {row}");
    if started {
        println!("a session running now keeps what it started with; `claudecat fleet sessions restart . {session}` on its machine applies the row");
    }
    Ok(())
}
