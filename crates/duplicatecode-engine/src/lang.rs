use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Python,
    TypeScript,
    Tsx,
    #[serde(rename = "csharp")]
    CSharp,
    Sql,
    Rust,
}

impl Lang {
    pub fn from_path(path: &Path) -> Option<Lang> {
        match path.extension()?.to_str()? {
            "py" => Some(Lang::Python),
            "ts" | "mts" | "cts" => Some(Lang::TypeScript),
            // plain JavaScript uses the TSX grammar: it parses JSX, which the TypeScript grammar does not
            "tsx" | "jsx" | "js" | "mjs" | "cjs" => Some(Lang::Tsx),
            "cs" => Some(Lang::CSharp),
            "sql" => Some(Lang::Sql),
            "rs" => Some(Lang::Rust),
            _ => None,
        }
    }

    pub fn ts_language(self) -> tree_sitter::Language {
        match self {
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Lang::Sql => tree_sitter_sequel::LANGUAGE.into(),
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
        }
    }

    /// Python, C#, Rust, SQL or the TypeScript family; units are only compared within a family.
    pub fn family(self) -> &'static str {
        match self {
            Lang::Python => "python",
            Lang::TypeScript | Lang::Tsx => "typescript",
            Lang::CSharp => "csharp",
            Lang::Sql => "sql",
            Lang::Rust => "rust",
        }
    }
}
