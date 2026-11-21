//! The specification API as data: every declaration a specification can
//! import, with its documentation comment, read from the TypeScript modules
//! embedded in the binary. The CLI serves this to agents, so the reference
//! they read matches the Bombadil they run.

use std::collections::HashMap;

use anyhow::{Result, bail};
use oxc::{
    allocator::Allocator,
    ast::ast::{
        Class, ClassElement, Comment, Declaration, Statement, TSAccessibility,
        TSModuleDeclaration, TSModuleDeclarationBody,
    },
    parser::Parser,
    span::{GetSpan, SourceType, Span},
};
use serde::Serialize;

use super::resolver;

/// One importable module of the specification package.
#[derive(Debug, Serialize)]
pub struct Module {
    /// What a specification imports, such as `@antithesishq/bombadil/browser`.
    pub specifier: String,
    pub exports: Vec<Export>,
    pub reexports: Vec<Reexport>,
}

/// A declaration exported by a module.
#[derive(Debug, Clone, Serialize)]
pub struct Export {
    pub name: String,
    pub kind: Kind,
    /// The documentation comment, without its comment markers.
    pub doc: Option<String>,
    /// The declaration as TypeScript, without function bodies.
    pub declaration: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Function,
    Const,
    Class,
    Interface,
    Type,
    Enum,
    Namespace,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Function => "function",
            Kind::Const => "const",
            Kind::Class => "class",
            Kind::Interface => "interface",
            Kind::Type => "type",
            Kind::Enum => "enum",
            Kind::Namespace => "namespace",
        }
    }
}

/// Names a module exports from another module.
#[derive(Debug, Serialize)]
pub struct Reexport {
    /// The module the names come from.
    pub from: String,
    /// The reexported names, or `None` for `export *`.
    pub names: Option<Vec<String>>,
}

/// The module that holds the package's plumbing. Specifications do not import
/// it; other modules reexport the parts of it that are public.
const INTERNAL: &str = "@antithesishq/bombadil/internal";

/// Every module a specification imports, in specifier order. Declarations
/// marked `@internal` are left out, and what a module reexports from the
/// internal module is listed as that module's own.
pub fn modules() -> Result<Vec<Module>> {
    let mut modules = resolver::embedded_modules()
        .into_iter()
        .map(|(specifier, source)| module(specifier, source))
        .collect::<Result<Vec<_>>>()?;
    let internal = modules
        .iter()
        .position(|module| module.specifier == INTERNAL)
        .map(|index| modules.remove(index));
    for module in &mut modules {
        let (from_internal, reexports): (Vec<_>, Vec<_>) =
            std::mem::take(&mut module.reexports)
                .into_iter()
                .partition(|reexport| reexport.from == INTERNAL);
        module.reexports = reexports;
        let names: Vec<String> = from_internal
            .into_iter()
            .flat_map(|reexport| reexport.names.unwrap_or_default())
            .collect();
        let internal = internal.iter().flat_map(|module| &module.exports);
        module.exports.extend(
            internal
                .filter(|export| names.contains(&export.name))
                .cloned(),
        );
    }
    Ok(modules)
}

fn module(specifier: String, source: &str) -> Result<Module> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
    if parsed.panicked || !parsed.errors.is_empty() {
        bail!("embedded module {specifier} does not parse");
    }
    let reader = Reader {
        source,
        docs: parsed
            .program
            .comments
            .iter()
            .filter(|comment| comment.is_jsdoc() && comment.is_leading())
            .map(|comment| (comment.attached_to, *comment))
            .collect(),
    };

    let mut exports = Vec::new();
    let mut reexports = Vec::new();
    for statement in &parsed.program.body {
        match statement {
            Statement::ExportNamedDeclaration(export) => {
                if let Some(from) = &export.source {
                    reexports.push(Reexport {
                        from: from.value.to_string(),
                        names: Some(
                            export
                                .specifiers
                                .iter()
                                .map(|s| s.exported.name().to_string())
                                .collect(),
                        ),
                    });
                }
                exports.extend(reader.exports(statement));
            }
            Statement::ExportAllDeclaration(export) => {
                reexports.push(Reexport {
                    from: export.source.value.to_string(),
                    names: None,
                });
            }
            _ => {}
        }
    }
    Ok(Module {
        specifier,
        exports,
        reexports,
    })
}

struct Reader<'a> {
    source: &'a str,
    /// Documentation comments by the offset of the token they precede.
    docs: HashMap<u32, Comment>,
}

impl Reader<'_> {
    /// The declarations that one `export` statement introduces.
    fn exports(&self, statement: &Statement) -> Vec<Export> {
        let Statement::ExportNamedDeclaration(export) = statement else {
            return Vec::new();
        };
        let Some(declaration) = &export.declaration else {
            return Vec::new();
        };
        let start = export.span.start;
        let doc = self.doc(start);
        if doc.as_deref().is_some_and(|doc| doc.contains("@internal")) {
            return Vec::new();
        }
        let one = |name: &str, kind, declaration| {
            vec![Export {
                name: name.to_string(),
                kind,
                doc: doc.clone(),
                declaration,
            }]
        };
        match declaration {
            Declaration::FunctionDeclaration(function) => {
                let Some(id) = &function.id else {
                    return Vec::new();
                };
                let end = function
                    .body
                    .as_ref()
                    .map_or(export.span.end, |body| body.span.start);
                one(&id.name, Kind::Function, self.slice(start, end))
            }
            Declaration::VariableDeclaration(variable) => variable
                .declarations
                .iter()
                .filter_map(|declarator| {
                    let name = declarator.id.get_identifier_name()?;
                    let end = declarator
                        .init
                        .as_ref()
                        .map_or(declarator.span.end, |init| init.span().start);
                    Some(Export {
                        name: name.to_string(),
                        kind: Kind::Const,
                        doc: doc.clone(),
                        declaration: self.slice(start, end),
                    })
                })
                .collect(),
            Declaration::ClassDeclaration(class) => {
                let Some(id) = &class.id else {
                    return Vec::new();
                };
                one(&id.name, Kind::Class, self.class(start, class))
            }
            Declaration::TSInterfaceDeclaration(interface) => one(
                &interface.id.name,
                Kind::Interface,
                self.slice(start, export.span.end),
            ),
            Declaration::TSTypeAliasDeclaration(alias) => one(
                &alias.id.name,
                Kind::Type,
                self.slice(start, export.span.end),
            ),
            Declaration::TSEnumDeclaration(enumeration) => one(
                &enumeration.id.name,
                Kind::Enum,
                self.slice(start, export.span.end),
            ),
            Declaration::TSModuleDeclaration(namespace) => one(
                &namespace.id.name(),
                Kind::Namespace,
                self.namespace(start, namespace),
            ),
            _ => Vec::new(),
        }
    }

    /// A class as its heading and the signatures of its public members.
    fn class(&self, start: u32, class: &Class) -> String {
        let mut members = Vec::new();
        for element in &class.body.body {
            let (span, end, accessibility) = match element {
                ClassElement::MethodDefinition(method) => (
                    method.span,
                    method
                        .value
                        .body
                        .as_ref()
                        .map_or(method.span.end, |body| body.span.start),
                    method.accessibility,
                ),
                ClassElement::PropertyDefinition(property) => {
                    (property.span, property.span.end, property.accessibility)
                }
                _ => continue,
            };
            if accessibility == Some(TSAccessibility::Private) {
                continue;
            }
            members.push(Member {
                doc: self.doc(span.start),
                declaration: self.slice(span.start, end),
            });
        }
        block(&self.slice(start, class.body.span.start), &members)
    }

    /// A namespace as its heading and the declarations it exports.
    fn namespace(&self, start: u32, namespace: &TSModuleDeclaration) -> String {
        let Some(TSModuleDeclarationBody::TSModuleBlock(body)) =
            &namespace.body
        else {
            return self.slice(start, namespace.span.end);
        };
        let members: Vec<Member> = body
            .body
            .iter()
            .flat_map(|statement| self.exports(statement))
            .map(|export| Member {
                doc: export.doc,
                declaration: export.declaration,
            })
            .collect();
        block(&self.slice(start, body.span.start), &members)
    }

    fn doc(&self, attached_to: u32) -> Option<String> {
        let comment = self.docs.get(&attached_to)?;
        let text = comment
            .content_span()
            .source_text(self.source)
            .lines()
            .map(|line| {
                let line = line.trim_start();
                let line = line.strip_prefix('*').unwrap_or(line);
                line.strip_prefix(' ').unwrap_or(line).trim_end()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    /// Source text from `start` to `end`, without the indentation of the
    /// line it starts on, a trailing `=`, or a trailing `;`.
    fn slice(&self, start: u32, end: u32) -> String {
        let text = Span::new(start, end).source_text(self.source);
        let line_start = self.source[..start as usize]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let indent = start as usize - line_start;
        let text = text
            .lines()
            .enumerate()
            .map(|(index, line)| {
                let leading = line.len() - line.trim_start().len();
                if index == 0 {
                    line
                } else {
                    &line[leading.min(indent)..]
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text = text.trim_end();
        let text = text.strip_suffix('=').unwrap_or(text).trim_end();
        text.strip_suffix(';').unwrap_or(text).to_string()
    }
}

struct Member {
    doc: Option<String>,
    declaration: String,
}

/// A braced block with one member per paragraph, each under its
/// documentation comment.
fn block(heading: &str, members: &[Member]) -> String {
    let mut text = format!("{heading} {{\n");
    for member in members {
        if let Some(doc) = member.doc.as_ref().filter(|d| !d.contains('\n')) {
            text.push_str(&format!("  /** {doc} */\n"));
        } else if let Some(doc) = &member.doc {
            text.push_str("  /**\n");
            for line in doc.lines() {
                text.push_str(format!("   * {line}").trim_end());
                text.push('\n');
            }
            text.push_str("   */\n");
        }
        for line in member.declaration.lines() {
            text.push_str(format!("  {line}").trim_end());
            text.push('\n');
        }
    }
    text.push('}');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn export<'a>(module: &'a Module, name: &str) -> &'a Export {
        module
            .exports
            .iter()
            .find(|export| export.name == name)
            .unwrap_or_else(|| panic!("{} has no {name}", module.specifier))
    }

    #[test]
    fn reads_declarations_and_docs() {
        let module = module(
            "example".to_string(),
            r#"
import { b } from "./b";

/**
 * Adds one.
 *
 * Second paragraph.
 */
export function increment(value: number): number {
  return value + 1;
}

export const limit: number = 10;

/** @internal */
export const hidden = 1;

/** A shape. */
export type Shape = { sides: number };

/** A counter. */
export class Counter {
  private count = 0;
  /** Counts up. */
  up(by: number): Counter {
    this.count += by;
    return this;
  }
}

export namespace Shapes {
  /** Builds a square. */
  export function square(): Shape {
    return { sides: 4 };
  }
}

export { b } from "./b";
export * from "./c";
"#,
        )
        .unwrap();

        let names: Vec<&str> =
            module.exports.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["increment", "limit", "Shape", "Counter", "Shapes"]);

        let increment = export(&module, "increment");
        assert_eq!(increment.kind, Kind::Function);
        assert_eq!(
            increment.doc.as_deref(),
            Some("Adds one.\n\nSecond paragraph.")
        );
        assert_eq!(
            increment.declaration,
            "export function increment(value: number): number"
        );

        let limit = export(&module, "limit");
        assert_eq!(limit.doc, None);
        assert_eq!(limit.declaration, "export const limit: number");

        assert_eq!(
            export(&module, "Shape").declaration,
            "export type Shape = { sides: number }"
        );
        assert_eq!(
            export(&module, "Counter").declaration,
            "export class Counter {\n  /** Counts up. */\n  up(by: number): Counter\n}"
        );
        assert_eq!(
            export(&module, "Shapes").declaration,
            "export namespace Shapes {\n  /** Builds a square. */\n  export function square(): Shape\n}"
        );

        assert_eq!(module.reexports.len(), 2);
        assert_eq!(module.reexports[0].from, "./b");
        assert_eq!(
            module.reexports[0].names.as_deref(),
            Some(&["b".to_string()][..])
        );
        assert_eq!(module.reexports[1].names, None);
    }

    #[test]
    fn embedded_modules_parse_and_are_documented() {
        let modules = modules().unwrap();
        let specifiers: Vec<&str> =
            modules.iter().map(|m| m.specifier.as_str()).collect();
        assert!(specifiers.contains(&"@antithesishq/bombadil"));
        assert!(specifiers.contains(&"@antithesishq/bombadil/browser"));
        assert!(
            specifiers.contains(&"@antithesishq/bombadil/terminal/defaults")
        );

        let undocumented: Vec<String> = modules
            .iter()
            .flat_map(|module| {
                module
                    .exports
                    .iter()
                    .filter(|export| export.doc.is_none())
                    .map(|export| {
                        format!("{} {}", module.specifier, export.name)
                    })
            })
            .collect();
        assert!(
            undocumented.is_empty(),
            "exports without a documentation comment:\n{}",
            undocumented.join("\n")
        );
    }
}
