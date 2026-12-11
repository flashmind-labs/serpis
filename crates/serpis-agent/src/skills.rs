//! Skills, as pi has them (the Agent Skills specification, agentskills.io): a directory with a
//! `SKILL.md` whose frontmatter names it and says when it applies, beside any scripts and
//! references it uses. The system prompt lists each skill's name, description and file; the
//! model reads the file when a task matches. `/skill:name args` sends a skill's instructions
//! with the message, for when it should apply for sure.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Its `SKILL.md` (or a standalone Markdown skill).
    pub file: PathBuf,
    /// Where it was found: `user` (serpis's), `pi` (pi's), `project`, `path` (a configured one),
    /// or `claude` (Claude Code's skill folders).
    pub source: String,
    /// Only for `/skill:name`: the model isn't offered it (`disable-model-invocation`).
    pub explicit_only: bool,
}

impl Skill {
    pub fn dir(&self) -> &Path {
        self.file.parent().unwrap_or(Path::new("."))
    }
}

/// Where to look, in order (the first skill of a name wins).
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// serpis's agent directory (`~/.serpis/agent`): its `skills`.
    pub agent_dir: PathBuf,
    /// pi's (`~/.pi/agent`): its `skills`, read only when serpis's agent directory has no
    /// `skills`.
    pub pi_dir: Option<PathBuf>,
    /// The paths pi's `skills` setting adds, read with pi's `skills`.
    pub pi_paths: Vec<PathBuf>,
    /// The working directory: its `.pi/skills`, and `.agents/skills` up to the repository root.
    pub cwd: PathBuf,
    /// More files or directories (pi's `skills` setting, `agent-skill-paths`).
    pub paths: Vec<PathBuf>,
    /// Also Claude Code's: `~/.claude/skills` and the project's `.claude/skills`.
    pub claude: bool,
    /// The home directory (`~/.agents/skills`, `~/.claude/skills`).
    pub home: PathBuf,
    /// Which of the skills serpis comes with ([`BUILTIN`]) to add, by name, after all the
    /// others: one of yours by the same name is used instead.
    pub builtin: Vec<String>,
}

/// The skills serpis comes with: (name, its SKILL.md). `report`: how to write the message that
/// ends a task (serpis draws one written that way as its parts). `diagrams`: when to draw a
/// diagram, and how to write one so serpis draws it. `challenge`: how an agent challenges
/// another's report (serpis places what it finds on that report); by name only. `whiteboard`:
/// how an agent runs a Whiteboard Defense with the person; by name only.
pub const BUILTIN: &[(&str, &str)] = &[
    ("report", include_str!("../../../skills/report/SKILL.md")),
    ("diagrams", include_str!("../../../skills/diagrams/SKILL.md")),
    ("challenge", include_str!("../../../skills/challenge/SKILL.md")),
    ("whiteboard", include_str!("../../../skills/whiteboard/SKILL.md")),
];

/// The skills serpis comes with, as files in `agent_dir`'s `builtin-skills` (a model reads a
/// skill from its file): written there, or rewritten when serpis's copy changed.
fn builtin_skills(agent_dir: &Path, wanted: &[String]) -> Vec<Skill> {
    BUILTIN
        .iter()
        .filter(|(name, _)| wanted.iter().any(|w| w == name))
        .filter_map(|(name, text)| {
            let file = agent_dir.join("builtin-skills").join(name).join("SKILL.md");
            if std::fs::read_to_string(&file).ok().as_deref() != Some(*text) {
                std::fs::create_dir_all(file.parent()?).ok()?;
                std::fs::write(&file, text).ok()?;
            }
            load(&file, "serpis")
        })
        .collect()
}

/// What has a model end each task with a report written as the `report` skill says, when it
/// has that skill (`skills`, or `also` by name: one it has itself). The skill's text comes
/// with it, so the model has it while it works, not only once it is done and has drafted the
/// report in another shape (one only it can read, it is told to load when it starts).
pub fn report_rule(skills: &[Skill], also: &HashSet<String>) -> Option<String> {
    let lead = "When you finish a task, or stop before it is done, your last message is a report";
    let scope = "A task is work you were asked to get done: changing code, running commands, tracking down a bug, a review. A question, research, a plan or ideas talked through get a conversational reply instead. If the person turns reports off for the chat, every reply is conversational until they turn them back on.";
    let skill = skills.iter().find(|s| s.name == "report" && !s.explicit_only);
    let text = skill.and_then(|s| std::fs::read_to_string(&s.file).ok());
    let body = text.as_deref().map(|t| frontmatter(t).map_or(t, |(_, b)| b).trim()).filter(|b| !b.is_empty());
    match body {
        Some(body) => Some(format!(
            "{lead}, written exactly as the `report` skill below says, every time, your reply to review comments too. Keep it in mind from the start. {scope} Another skill, the person or their review comments may say what to report (a review's findings, \"say what you did for each\"): that decides what goes in, the skill decides the shape.\n\n<skill name=\"report\">\n{body}\n</skill>"
        )),
        None => (skill.is_some() || also.contains("report")).then(|| {
            format!("{lead}: load the `report` skill when you start a task, not when you finish it, and write the report exactly as it says, every time, your reply to review comments too. {scope}")
        }),
    }
}

/// When the agent itself may suggest a Whiteboard Defense after complex, customer-facing work
/// (`chat-whiteboard-nudge` is `"auto"` or `"agent"`), tell it how to flag a report with a
/// one-line `**Whiteboard:**` note so serpis can offer the person a defense.
pub fn whiteboard_rule(skills: &[Skill], nudge: &str) -> Option<String> {
    if !matches!(nudge, "auto" | "agent") || !skills.iter().any(|s| s.name == "whiteboard") {
        return None;
    }
    Some(
        "When a report finishes substantial customer-facing or architectural work (meaningful tradeoffs, security or failure-mode assumptions, concurrency, data structures, or subtle edge cases — never trivial fixes or PoCs), you may add one line at the end of the report's intro before `## Needs you` or `## Changed`: `**Whiteboard:** <one-line reason naming the riskiest tradeoff or failure mode>` so serpis can offer the person a Whiteboard Defense.".into(),
    )
}

/// The rules serpis adds for its skills, in order: [`report_rule`], then [`whiteboard_rule`].
pub fn rules(skills: &[Skill], also: &HashSet<String>, nudge: &str) -> Vec<String> {
    report_rule(skills, also).into_iter().chain(whiteboard_rule(skills, nudge)).collect()
}

/// Every skill the places hold, the first of each name kept.
pub fn discover(p: &Places) -> Vec<Skill> {
    let mut found = Vec::new();
    let home = &p.home;
    let own = p.agent_dir.join("skills");
    let pi = p.pi_dir.as_ref().filter(|_| !own.exists());
    let mut dirs: Vec<(PathBuf, &str)> = vec![(own.clone(), "user")];
    if let Some(pi) = pi {
        dirs.push((pi.join("skills"), "pi"));
        dirs.extend(p.pi_paths.iter().map(|d| (d.clone(), "pi")));
    }
    dirs.extend([(p.cwd.join(".pi").join("skills"), "project"), (home.join(".agents").join("skills"), "user")]);
    // `.agents/skills` from the working directory up, stopping at the repository's root.
    for d in p.cwd.ancestors() {
        dirs.push((d.join(".agents").join("skills"), "project"));
        if d.join(".git").exists() {
            break;
        }
    }
    for path in &p.paths {
        dirs.push((path.clone(), "path"));
    }
    if p.claude {
        dirs.push((home.join(".claude").join("skills"), "claude"));
        dirs.push((p.cwd.join(".claude").join("skills"), "claude"));
    }
    let mut seen_files = HashSet::new();
    let mut names = HashSet::new();
    for (dir, source) in dirs {
        let mut here = Vec::new();
        if dir.is_file() {
            here.extend(load(&dir, source));
        } else {
            walk(&dir, source, true, &mut here);
        }
        for s in here {
            let real = std::fs::canonicalize(&s.file).unwrap_or_else(|_| s.file.clone());
            if seen_files.insert(real) && names.insert(s.name.clone()) {
                found.push(s);
            }
        }
    }
    for s in builtin_skills(&p.agent_dir, &p.builtin) {
        if names.insert(s.name.clone()) {
            found.push(s);
        }
    }
    found
}

/// The names of Claude Code's own skills (`~/.claude/skills`, the project's `.claude/skills`):
/// what a Claude Code chat has already.
pub fn claude_names(home: &Path, cwd: &Path) -> HashSet<String> {
    let mut out = Vec::new();
    for dir in [home.join(".claude").join("skills"), cwd.join(".claude").join("skills")] {
        walk(&dir, "claude", true, &mut out);
    }
    out.into_iter().map(|s| s.name).collect()
}

/// A directory's skills: itself when it holds `SKILL.md`, else what its subdirectories hold
/// (and, at its top, Markdown files that describe themselves).
fn walk(dir: &Path, source: &str, top: bool, out: &mut Vec<Skill>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    if entries.iter().any(|e| e.file_name() == "SKILL.md") {
        out.extend(load(&dir.join("SKILL.md"), source));
        return;
    }
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let path = e.path();
        if path.is_dir() {
            walk(&path, source, false, out);
        } else if top && name.ends_with(".md") {
            out.extend(load(&path, source));
        }
    }
}

/// A skill from its file: None without a description (a standalone file without frontmatter
/// isn't one).
fn load(file: &Path, source: &str) -> Option<Skill> {
    let text = std::fs::read_to_string(file).ok()?;
    let (front, _) = frontmatter(&text)?;
    let field = |k: &str| front.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let description = field("description").filter(|d| !d.trim().is_empty())?;
    let dir_name = file.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = field("name").filter(|n| !n.is_empty()).unwrap_or(dir_name);
    Some(Skill {
        name,
        description: description.trim().to_string(),
        file: file.to_path_buf(),
        source: source.to_string(),
        explicit_only: field("disable-model-invocation").as_deref() == Some("true"),
    })
}

/// A Markdown file's YAML frontmatter, as its top-level `key: value` pairs (strings: quoted,
/// plain, folded `>` or literal `|`, continued on indented lines), and the text after it.
pub fn frontmatter(text: &str) -> Option<(Vec<(String, String)>, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text.strip_prefix("---")?;
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("\n---").map(|i| (i, i + 4))?;
    let (yaml, body) = (&rest[..end.0], &rest[end.1..]);
    let body = body.split_once('\n').map(|(_, b)| b).unwrap_or("");
    let mut out: Vec<(String, String)> = Vec::new();
    let mut block: Option<(char, Vec<String>)> = None;
    for line in yaml.lines() {
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented || line.trim().is_empty() {
            let t = line.trim();
            match (&mut block, out.last_mut()) {
                (Some((_, lines)), _) => lines.push(t.to_string()),
                (None, Some((_, v))) if !t.is_empty() && !t.starts_with('-') => {
                    if !v.is_empty() {
                        v.push(' ');
                    }
                    v.push_str(t);
                }
                _ => {}
            }
            continue;
        }
        if let Some((style, lines)) = block.take()
            && let Some((_, v)) = out.last_mut()
        {
            *v = join_block(style, &lines);
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        let value = if v.starts_with('|') || v.starts_with('>') {
            block = Some((v.chars().next().unwrap_or('>'), Vec::new()));
            String::new()
        } else {
            unquote(v)
        };
        out.push((k.trim().to_string(), value));
    }
    if let Some((style, lines)) = block
        && let Some((_, v)) = out.last_mut()
    {
        *v = join_block(style, &lines);
    }
    Some((out, body))
}

fn join_block(style: char, lines: &[String]) -> String {
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let s = if style == '|' { lines.join("\n") } else { lines.join(" ") };
    s.trim().to_string()
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
        let inner = &v[1..v.len() - 1];
        return if v.starts_with('"') { inner.replace("\\\"", "\"").replace("\\n", "\n") } else { inner.replace("''", "'") };
    }
    v.to_string()
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// What the system prompt says of the skills the model may load (pi's words): empty when
/// there are none.
pub fn for_prompt(skills: &[Skill], read_tool: &str) -> String {
    let offered: Vec<&Skill> = skills.iter().filter(|s| !s.explicit_only).collect();
    if offered.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "The following skills provide specialized instructions for specific tasks.".to_string(),
        format!("Use the {read_tool} tool to load a skill's file when the task matches its description."),
        "When a skill file references a relative path, resolve it against the skill directory (parent of SKILL.md / dirname of the path) and use that absolute path in tool commands.".to_string(),
        String::new(),
        "<available_skills>".to_string(),
    ];
    for s in offered {
        lines.push("  <skill>".into());
        lines.push(format!("    <name>{}</name>", escape(&s.name)));
        lines.push(format!("    <description>{}</description>", escape(&s.description)));
        lines.push(format!("    <location>{}</location>", escape(&s.file.to_string_lossy())));
        lines.push("  </skill>".into());
    }
    lines.push("</available_skills>".into());
    lines.join("\n")
}

/// `/skill:name args`: the skill's instructions (as pi sends them), then the args. None when
/// the text isn't one, or names no skill.
pub fn expand(text: &str, skills: &[Skill]) -> Option<String> {
    let rest = text.strip_prefix("/skill:")?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (rest.trim(), ""),
    };
    let skill = skills.iter().find(|s| s.name == name)?;
    let content = std::fs::read_to_string(&skill.file).ok()?;
    let body = frontmatter(&content).map(|(_, b)| b).unwrap_or(&content).trim();
    let block = format!("<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{body}\n</skill>", skill.name, skill.file.display(), skill.dir().display());
    Some(if args.is_empty() { block } else { format!("{block}\n\n{args}") })
}

/// A message as sent, as typed: `/skill:name args` for one a skill was expanded into.
pub fn as_typed(text: &str) -> Option<String> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once('"')?;
    let after = rest.split_once("\n</skill>").map(|(_, a)| a.trim()).unwrap_or("");
    Some(if after.is_empty() { format!("/skill:{name}") } else { format!("/skill:{name} {after}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    #[test]
    fn serpis_comes_with_the_report_skill() {
        let root = std::env::temp_dir().join(format!("serpis-builtin-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (agent, cwd) = (root.join("agent"), root.join("project"));
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        let places = Places { agent_dir: agent.clone(), cwd: cwd.clone(), home: root.join("home"), builtin: vec!["report".into(), "diagrams".into()], ..Default::default() };
        let skills = discover(&places);
        let report = skills.iter().find(|s| s.name == "report").expect("the report skill");
        assert_eq!(report.source, "serpis");
        // A file the model can read, as serpis has it.
        assert_eq!(std::fs::read_to_string(&report.file).unwrap(), BUILTIN[0].1);
        // Its text comes with the rule, without the frontmatter.
        let rule = report_rule(&skills, &HashSet::new()).unwrap();
        assert!(rule.contains("`## Needs you`") && !rule.contains("description:"), "{rule}");
        assert!(rule.contains("turns reports off for the chat"), "{rule}");
        // An old copy is brought up to date.
        std::fs::write(&report.file, "---\ndescription: old\n---\n").unwrap();
        assert_eq!(std::fs::read_to_string(&discover(&places).into_iter().find(|s| s.name == "report").unwrap().file).unwrap(), BUILTIN[0].1);
        // One of yours by that name is used instead.
        write(&agent.join("skills/report/SKILL.md"), "---\nname: report\ndescription: Mine.\n---\n");
        let mine = discover(&places).into_iter().find(|s| s.name == "report").unwrap();
        assert_eq!((mine.source.as_str(), mine.description.as_str()), ("user", "Mine."));
        // With nothing to bring, it is to be loaded.
        assert!(report_rule(&[mine], &HashSet::new()).is_some_and(|r| r.contains("load the `report` skill when you start") && r.contains("turns reports off for the chat")));
        // Off: neither it nor the rule.
        std::fs::remove_dir_all(agent.join("skills")).unwrap();
        let diagrams = skills.iter().find(|s| s.name == "diagrams").expect("the diagrams skill");
        assert_eq!(std::fs::read_to_string(&diagrams.file).unwrap(), BUILTIN[1].1);
        // Each on its own: only the diagrams skill.
        let only = discover(&Places { builtin: vec!["diagrams".into()], ..places.clone() });
        assert_eq!(only.iter().filter(|s| s.source == "serpis").map(|s| s.name.as_str()).collect::<Vec<_>>(), ["diagrams"]);
        let none = discover(&Places { builtin: vec![], ..places.clone() });
        assert!(none.iter().all(|s| s.name != "report"));
        assert_eq!(report_rule(&none, &HashSet::new()), None);
        // Claude Code's own skill of that name counts.
        assert!(report_rule(&none, &HashSet::from(["report".to_string()])).is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn frontmatter_reads_the_usual_forms() {
        let (f, body) = frontmatter("---\nname: pdf\ndescription: >\n  Extract text.\n  Use for PDFs.\nquoted: \"a \\\"b\\\"\"\nflag: true\n---\n# Body\n").unwrap();
        let get = |k: &str| f.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("name"), Some("pdf"));
        assert_eq!(get("description"), Some("Extract text. Use for PDFs."));
        assert_eq!(get("quoted"), Some("a \"b\""));
        assert_eq!(get("flag"), Some("true"));
        assert_eq!(body, "# Body\n");
        // A plain value continued on indented lines.
        let (f, _) = frontmatter("---\ndescription: one\n  two\n---\n").unwrap();
        assert_eq!(f[0].1, "one two");
        assert!(frontmatter("# no frontmatter").is_none());
    }

    #[test]
    fn skills_are_found_listed_and_expanded_as_pi_does() {
        let root = std::env::temp_dir().join(format!("serpis-skills-{}", std::process::id()));
        let agent = root.join("agent");
        let cwd = root.join("project");
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        write(&agent.join("skills/eng/review/SKILL.md"), "---\nname: review\ndescription: Review code. Use when asked to review.\n---\nRead the diff.\n");
        write(&agent.join("skills/eng/review/refs/x.md"), "not a skill");
        write(&agent.join("skills/quiet/SKILL.md"), "---\ndescription: Only by name.\ndisable-model-invocation: true\n---\nShh.\n");
        write(&agent.join("skills/notes.md"), "# just notes");
        // The project's own, and one by a name already taken (the first wins).
        write(&cwd.join(".pi/skills/deploy/SKILL.md"), "---\ndescription: Deploy <it> & check.\n---\nRun ./deploy.sh.\n");
        write(&cwd.join(".agents/skills/review/SKILL.md"), "---\nname: review\ndescription: Another.\n---\n");
        // pi's: its folder and the paths its settings add, unused while serpis has its own.
        write(&root.join("pi/skills/pi-only/SKILL.md"), "---\ndescription: From pi.\n---\n");
        write(&root.join("pi-extra/added/SKILL.md"), "---\ndescription: Added by pi's settings.\n---\n");
        let places = Places { agent_dir: agent.clone(), pi_dir: Some(root.join("pi")), pi_paths: vec![root.join("pi-extra")], cwd: cwd.clone(), paths: vec![], claude: false, home: root.join("home"), builtin: vec![] };
        let skills = discover(&places);
        let names: Vec<(&str, &str)> = skills.iter().map(|s| (s.name.as_str(), s.source.as_str())).collect();
        assert_eq!(names, [("review", "user"), ("quiet", "user"), ("deploy", "project")], "named by their folder when frontmatter doesn't");
        let without_own = discover(&Places { agent_dir: root.join("no-agent"), ..places.clone() });
        let names: Vec<(&str, &str)> = without_own.iter().map(|s| (s.name.as_str(), s.source.as_str())).collect();
        assert_eq!(names, [("pi-only", "pi"), ("added", "pi"), ("deploy", "project"), ("review", "project")]);
        let prompt = for_prompt(&skills, "read");
        assert!(prompt.contains("<name>review</name>") && prompt.contains("Deploy &lt;it&gt; &amp; check."), "{prompt}");
        assert!(!prompt.contains("quiet"), "an explicit-only skill isn't offered");
        let sent = expand("/skill:deploy to staging", &skills).unwrap();
        assert!(sent.starts_with("<skill name=\"deploy\" location=\"") && sent.contains("\nReferences are relative to ") && sent.contains("\n\nRun ./deploy.sh.\n</skill>\n\nto staging"), "{sent}");
        assert_eq!(as_typed(&sent).as_deref(), Some("/skill:deploy to staging"));
        assert!(expand("/skill:quiet", &skills).is_some(), "by name it still works");
        assert_eq!(expand("/skill:nope x", &skills), None);
        assert_eq!(expand("hello", &skills), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn whiteboard_skill_is_explicit_only_and_rule_respects_nudge_mode() {
        let root = std::env::temp_dir().join(format!("serpis-whiteboard-skill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (agent, cwd) = (root.join("agent"), root.join("project"));
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        let places = Places { agent_dir: agent, cwd, home: root.join("home"), builtin: vec!["whiteboard".into()], ..Default::default() };
        let skills = discover(&places);
        let wb = skills.iter().find(|s| s.name == "whiteboard").expect("whiteboard skill");
        assert!(wb.explicit_only);
        assert!(!for_prompt(&skills, "read").contains("<name>whiteboard</name>"));
        assert!(expand("/skill:whiteboard start", &skills).is_some_and(|t| t.contains("Whiteboard Defense")));
        assert!(whiteboard_rule(&skills, "auto").is_some_and(|r| r.contains("**Whiteboard:**")));
        assert!(whiteboard_rule(&skills, "agent").is_some());
        assert_eq!(whiteboard_rule(&skills, "off"), None);
        assert_eq!(whiteboard_rule(&[], "auto"), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
