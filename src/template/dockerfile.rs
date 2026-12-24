//! Reads a Dockerfile into the steps of a [`Template`].

use super::{CopyOptions, Template};
use crate::error::{Error, Result};

/// The ready command the official SDKs give a start command from a Dockerfile.
const READY: &str = "sleep 20";

struct Instruction {
    line: usize,
    name: String,
    rest: String,
}

/// The arguments of `RUN`, `CMD` and `ENTRYPOINT`.
enum Command {
    Shell(String),
    Exec(Vec<String>),
}

fn wrong(line: usize, message: impl std::fmt::Display) -> Error {
    Error::InvalidArgument(format!("Dockerfile, line {line}: {message}"))
}

pub(super) fn parse(text: &str) -> Result<Template> {
    let instructions = instructions(text)?;
    let mut rest = instructions.iter();
    let from = rest
        .next()
        .ok_or_else(|| Error::InvalidArgument("the Dockerfile has no FROM".into()))?;
    if from.name != "FROM" {
        return Err(wrong(from.line, "a Dockerfile starts with FROM (ARG before it is not supported)"));
    }
    let image = match &words(from)?[..] {
        [image] => image.clone(),
        [image, word, _] if word.eq_ignore_ascii_case("as") => image.clone(),
        _ => return Err(wrong(from.line, "FROM takes one image")),
    };
    let mut template = Template::from_image(image).set_user("root").set_workdir("/");
    let (mut user, mut workdir) = (false, false);
    let (mut cmd, mut entrypoint) = (None, None);
    for i in rest {
        template = match i.name.as_str() {
            "FROM" => return Err(wrong(i.line, "only one stage is supported")),
            "RUN" => template.run_cmd(match command(i)? {
                Command::Shell(text) => text,
                Command::Exec(words) => join(&words),
            }),
            "COPY" | "ADD" => copy(template, i)?,
            "WORKDIR" => {
                workdir = true;
                template.set_workdir(single(i)?)
            }
            "USER" => {
                user = true;
                template.set_user(single(i)?)
            }
            "ENV" | "ARG" => template.set_envs(pairs(i)?),
            "CMD" => {
                cmd = Some(command(i)?);
                template
            }
            "ENTRYPOINT" => {
                entrypoint = Some(command(i)?);
                template
            }
            "EXPOSE" | "VOLUME" | "LABEL" | "MAINTAINER" => template,
            other => return Err(wrong(i.line, format!("{other} is not supported"))),
        };
    }
    if let Some(start) = start(entrypoint, cmd).filter(|s| !s.trim().is_empty()) {
        template = template.set_start_cmd(start, READY);
    }
    if !user {
        template = template.set_user("user");
    }
    if !workdir {
        template = template.set_workdir("/home/user");
    }
    Ok(template)
}

/// Docker's rules: an exec `ENTRYPOINT` gets `CMD` as arguments, a shell one ignores it.
fn start(entrypoint: Option<Command>, cmd: Option<Command>) -> Option<String> {
    match (entrypoint, cmd) {
        (Some(Command::Shell(text)), _) | (None, Some(Command::Shell(text))) => Some(text),
        (Some(Command::Exec(mut words)), cmd) => {
            match cmd {
                Some(Command::Exec(args)) => words.extend(args),
                Some(Command::Shell(text)) => words.extend(["/bin/sh".into(), "-c".into(), text]),
                None => {}
            }
            Some(join(&words))
        }
        (None, Some(Command::Exec(words))) => Some(join(&words)),
        (None, None) => None,
    }
}

/// The instructions with continued lines joined; comments, also between continued lines, are dropped.
fn instructions(text: &str) -> Result<Vec<Instruction>> {
    let mut out = Vec::new();
    let mut open: Option<(usize, String)> = None;
    for (n, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let trimmed = line.trim();
        if let Some(comment) = trimmed.strip_prefix('#') {
            let directive = comment.trim().to_ascii_lowercase().replace(' ', "");
            if out.is_empty() && directive.starts_with("escape=") && directive != "escape=\\" {
                return Err(wrong(n + 1, "another escape character is not supported"));
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        let (start, mut joined) = open.take().unwrap_or((n + 1, String::new()));
        match line.trim_end().strip_suffix('\\') {
            Some(part) => {
                joined.push_str(part);
                open = Some((start, joined));
            }
            None => {
                joined.push_str(line.trim_end());
                out.push(instruction(start, &joined)?);
            }
        }
    }
    match open {
        Some((start, joined)) => {
            out.push(instruction(start, &joined)?);
            Ok(out)
        }
        None => Ok(out),
    }
}

fn instruction(line: usize, text: &str) -> Result<Instruction> {
    let text = text.trim();
    let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let name = name.to_ascii_uppercase();
    let heredoc = rest
        .match_indices("<<")
        .any(|(at, _)| rest[at + 2..].starts_with(|c: char| c.is_alphabetic() || matches!(c, '-' | '"' | '\'' | '_')));
    if heredoc && matches!(name.as_str(), "RUN" | "COPY" | "ADD") {
        return Err(wrong(line, "here-documents are not supported"));
    }
    Ok(Instruction {
        line,
        name,
        rest: rest.trim().to_owned(),
    })
}

/// Splits at spaces outside of quotes and takes quotes and escapes away; `$NAME` stays for the server.
fn split(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.get_or_insert_with(String::new).push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (_, '\\') => word.get_or_insert_with(String::new).push(chars.next()?),
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (_, c) => word.get_or_insert_with(String::new).push(c),
        }
    }
    out.extend(word);
    quote.is_none().then_some(out)
}

fn words(i: &Instruction) -> Result<Vec<String>> {
    let words = split(&i.rest).ok_or_else(|| wrong(i.line, "a quote is not closed"))?;
    match words.first() {
        Some(flag) if flag.starts_with("--") => Err(wrong(i.line, format!("the flag `{flag}` is not supported"))),
        _ => Ok(words),
    }
}

fn single(i: &Instruction) -> Result<String> {
    match <[String; 1]>::try_from(words(i)?) {
        Ok([word]) => Ok(word),
        Err(_) => Err(wrong(i.line, format!("{} takes one argument", i.name))),
    }
}

fn pairs(i: &Instruction) -> Result<Vec<(String, String)>> {
    let words = words(i)?;
    let old_form = i.name == "ENV" && words.first().is_some_and(|w| !w.contains('='));
    if words.is_empty() || old_form {
        return Err(wrong(i.line, format!("{} takes NAME=value", i.name)));
    }
    Ok(words
        .into_iter()
        .map(|w| match w.split_once('=') {
            Some((name, value)) => (name.to_owned(), value.to_owned()),
            None => (w, String::new()),
        })
        .collect())
}

fn command(i: &Instruction) -> Result<Command> {
    if i.rest.starts_with("--") {
        return Err(wrong(i.line, format!("flags of {} are not supported", i.name)));
    }
    if i.rest.starts_with('[') {
        if let Ok(words) = serde_json::from_str(&i.rest) {
            return Ok(Command::Exec(words));
        }
    }
    if i.rest.is_empty() {
        return Err(wrong(i.line, format!("{} needs a command", i.name)));
    }
    Ok(Command::Shell(i.rest.clone()))
}

fn copy(mut template: Template, i: &Instruction) -> Result<Template> {
    let mut options = CopyOptions::default();
    let mut rest = i.rest.as_str();
    while rest.starts_with("--") {
        let (flag, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        rest = after.trim_start();
        match flag.split_once('=') {
            Some(("--chown", user)) => options.user = Some(user.to_owned()),
            Some(("--chmod", mode)) => {
                options.mode = Some(u32::from_str_radix(mode, 8).map_err(|_| wrong(i.line, format!("`{mode}` is no octal mode")))?);
            }
            _ => return Err(wrong(i.line, format!("the flag `{flag}` is not supported"))),
        }
    }
    let mut words = match serde_json::from_str(rest) {
        Ok(words) => words,
        Err(_) => split(rest).ok_or_else(|| wrong(i.line, "a quote is not closed"))?,
    };
    let dest = words.pop().filter(|_| !words.is_empty());
    let dest = dest.ok_or_else(|| wrong(i.line, format!("{} takes sources and a destination", i.name)))?;
    for src in words {
        if i.name == "ADD" && (src.contains("://") || src.starts_with("git@")) {
            return Err(wrong(i.line, "ADD of a URL is not supported"));
        }
        template = template.copy_with(src, dest.clone(), options.clone())?;
    }
    Ok(template)
}

fn quote(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(safe) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

fn join(words: &[String]) -> String {
    words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")
}
