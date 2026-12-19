use std::fmt::Write as _;

use anyhow::{Result, bail};
use bombadil::specification::reference::{self, Export, Module};
use serde::Serialize;

#[derive(clap::Subcommand)]
pub enum Command {
    /// List the modules a specification can import and what they export
    ///
    /// Each export is listed with its kind and the first sentence of its
    /// documentation. The modules and documentation are those built into
    /// this version of Bombadil.
    List {
        /// List only MODULE, such as browser or @antithesishq/bombadil/browser
        #[arg(long, value_name = "MODULE")]
        module: Option<String>,
        /// Print the modules with full documentation as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print the documentation and declaration of an export
    ///
    /// NAME is an exported name such as always or ActionTemplate. If no
    /// export has that name, describe prints the declarations that mention
    /// it, which finds an action such as TypeText or a member such as
    /// CharSet.fromRange.
    Describe {
        name: String,
        /// Look only in MODULE, such as browser or @antithesishq/bombadil/browser
        #[arg(long, value_name = "MODULE")]
        module: Option<String>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
}

pub fn run(command: Command) -> Result<()> {
    let output = match command {
        Command::List { module, json } => {
            let modules = modules(module.as_deref())?;
            if json {
                to_json(&modules)?
            } else {
                list(&modules)
            }
        }
        Command::Describe { name, module, json } => {
            let modules = modules(module.as_deref())?;
            let found = find(&modules, &name);
            if found.is_empty() {
                bail!(
                    "no export is named {name:?} or mentions it; \
                     run `bombadil api list` to see what exists"
                );
            }
            if json {
                to_json(&found)?
            } else {
                describe(&name, &found)
            }
        }
    };
    print!("{output}");
    Ok(())
}

const PACKAGE: &str = "@antithesishq/bombadil";

/// The embedded modules, or the one that `filter` names by its specifier or
/// by its path within the package.
fn modules(filter: Option<&str>) -> Result<Vec<Module>> {
    let mut modules = reference::modules()?;
    let Some(filter) = filter else {
        return Ok(modules);
    };
    let known: Vec<String> =
        modules.iter().map(|m| m.specifier.clone()).collect();
    modules.retain(|module| {
        module.specifier == filter
            || module.specifier == format!("{PACKAGE}/{filter}")
    });
    if modules.is_empty() {
        bail!(
            "no module {filter:?}; the modules are:\n{}",
            known.join("\n")
        );
    }
    Ok(modules)
}

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(value)? + "\n")
}

fn list(modules: &[Module]) -> String {
    let mut output = String::new();
    for (index, module) in modules.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let _ = writeln!(output, "{}", module.specifier);
        let width = module
            .exports
            .iter()
            .map(|export| export.name.len())
            .max()
            .unwrap_or(0);
        for export in &module.exports {
            let line = format!(
                "  {:width$}  {:9}  {}",
                export.name,
                export.kind.name(),
                summary(export),
            );
            let _ = writeln!(output, "{}", line.trim_end());
        }
        for reexport in &module.reexports {
            let names = match &reexport.names {
                Some(names) => names.join(", "),
                None => "everything".to_string(),
            };
            let _ = writeln!(
                output,
                "  also exports {names} from {}",
                reexport.from
            );
        }
    }
    output
}

/// The first sentence of an export's documentation, on one line.
fn summary(export: &Export) -> String {
    let Some(doc) = &export.doc else {
        return String::new();
    };
    let paragraph = doc
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match paragraph.find(". ") {
        Some(end) => paragraph[..=end].to_string(),
        None => paragraph,
    }
}

#[derive(Serialize)]
struct Found<'a> {
    module: &'a str,
    /// Whether the export has the name asked for, or only mentions it.
    #[serde(rename = "match")]
    matched: Match,
    #[serde(flatten)]
    export: &'a Export,
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Match {
    Name,
    Mention,
}

/// The exports named `name`, or failing that, the exports whose declaration
/// mentions it. A dotted name such as `CharSet.fromRange` is looked up by
/// its first part.
fn find<'a>(modules: &'a [Module], name: &str) -> Vec<Found<'a>> {
    let exports = || {
        modules.iter().flat_map(|module| {
            module
                .exports
                .iter()
                .map(|export| (&*module.specifier, export))
        })
    };
    let first = name.split('.').next().unwrap_or(name);
    let named: Vec<Found> = exports()
        .filter(|(_, export)| export.name == first)
        .map(|(module, export)| Found {
            module,
            matched: Match::Name,
            export,
        })
        .collect();
    if !named.is_empty() {
        return named;
    }
    exports()
        .filter(|(_, export)| mentions(&export.declaration, name))
        .map(|(module, export)| Found {
            module,
            matched: Match::Mention,
            export,
        })
        .collect()
}

/// Whether `text` contains `word` as a whole identifier.
fn mentions(text: &str, word: &str) -> bool {
    let is_identifier = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(is_identifier) && !after.is_some_and(is_identifier)
    })
}

fn describe(name: &str, found: &[Found]) -> String {
    let mut output = String::new();
    if found.iter().all(|found| found.matched == Match::Mention) {
        let _ = writeln!(
            output,
            "No export is named `{name}`. These declarations mention it.\n"
        );
    }
    for (index, found) in found.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        let export = found.export;
        let _ = writeln!(output, "## {}\n", export.name);
        let kind = export.kind.name();
        let kind = kind[..1].to_uppercase() + &kind[1..];
        let _ = writeln!(output, "{kind} in `{}`.\n", found.module);
        if let Some(doc) = &export.doc {
            let _ = writeln!(output, "{doc}\n");
        }
        let _ = writeln!(output, "```typescript\n{}\n```", export.declaration);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_names_every_module_and_summarizes_exports() {
        let output = list(&modules(None).unwrap());
        assert!(output.starts_with("@antithesishq/bombadil\n"), "{output}");
        assert!(output.contains("\n@antithesishq/bombadil/terminal\n"));
        let always = output
            .lines()
            .find(|line| line.trim_start().starts_with("always "))
            .unwrap();
        assert!(always.contains("function"), "{always}");
        assert!(always.ends_with('.'), "{always}");
    }

    #[test]
    fn module_filter_takes_a_path_or_a_specifier() {
        for filter in ["browser", "@antithesishq/bombadil/browser"] {
            let modules = modules(Some(filter)).unwrap();
            assert_eq!(modules.len(), 1);
            assert_eq!(modules[0].specifier, "@antithesishq/bombadil/browser");
        }
        assert!(modules(Some("nowhere")).is_err());
    }

    #[test]
    fn describe_finds_names_then_mentions() {
        let modules = modules(None).unwrap();

        let named = find(&modules, "eventually");
        assert_eq!(named.len(), 1);
        assert!(named[0].matched == Match::Name);
        let output = describe("eventually", &named);
        assert!(output.starts_with("## eventually\n"), "{output}");
        assert!(output.contains("Function in `@antithesishq/bombadil`."));
        assert!(output.contains("export function eventually("), "{output}");

        // Both drivers have an action named TypeText; neither exports it.
        let mentioned = find(&modules, "TypeText");
        assert!(mentioned.iter().all(|f| f.matched == Match::Mention));
        let from: Vec<&str> = mentioned.iter().map(|f| f.module).collect();
        assert!(from.contains(&"@antithesishq/bombadil/browser"), "{from:?}");
        assert!(
            from.contains(&"@antithesishq/bombadil/terminal"),
            "{from:?}"
        );
        assert!(describe("TypeText", &mentioned).starts_with("No export"));

        let member = find(&modules, "CharSet.fromRange");
        assert_eq!(member.len(), 1);
        assert_eq!(member[0].export.name, "CharSet");

        assert!(find(&modules, "noSuchThing").is_empty());
    }

    #[test]
    fn mentions_matches_whole_identifiers_only() {
        assert!(mentions("{ TypeText: String }", "TypeText"));
        assert!(!mentions("{ TypeTextual: String }", "TypeText"));
        assert!(!mentions("{ myTypeText: String }", "TypeText"));
    }
}
