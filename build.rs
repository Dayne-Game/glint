//! Precompile the bundled syntax definitions (plus syntect's defaults) into a binary dump.
//! Parsing and linking these grammars at runtime takes over a second; loading the dump is instant.

use std::path::PathBuf;
use syntect::parsing::{SyntaxDefinition, SyntaxSet};

// Order matters: Vue embeds the TypeScript and SCSS scopes.
const EXTRA: &[&str] = &[
    "TypeScript.sublime-syntax",
    "TypeScriptReact.sublime-syntax",
    "SCSS.sublime-syntax",
    "Sass.sublime-syntax",
    "Vue.sublime-syntax",
    "Blade.sublime-syntax",
];

fn main() {
    println!("cargo:rerun-if-changed=assets/syntaxes");
    println!("cargo:rerun-if-changed=build.rs");
    let mut builder = SyntaxSet::load_defaults_newlines().into_builder();
    for name in EXTRA {
        let path = PathBuf::from("assets/syntaxes").join(name);
        let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let def = SyntaxDefinition::load_from_str(&src, true, None)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        builder.add(def);
    }
    let set = builder.build();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("syntaxes.packdump");
    syntect::dumps::dump_to_file(&set, &out).expect("writing syntax dump");
}
