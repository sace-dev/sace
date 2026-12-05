//! Zero-Git project creation (#160): `POST /v1/repos/new` and `sace new` scaffold one of the
//! offline [`ProjectTemplate`]s into `<data_dir>/projects/<name>` and import it as the root
//! `main` commit of a fresh SACE repo. Nothing touches the network and no Git repository is
//! created unless the caller asks for one (`init_git`).
//!
//! Every template is a pure function of `(template, name, description)`: the same request always
//! yields byte-identical files. The project directory is assembled in a hidden staging directory
//! next to its final path and renamed into place only once complete, so a failure never leaves a
//! half-written project behind.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

/// Subdirectory of the server data dir that holds every created project.
pub const PROJECTS_DIR: &str = "projects";

/// Longest accepted project description (characters).
pub const MAX_DESCRIPTION_LEN: usize = 512;

/// Project names that collide with REST routes (`/v1/repos/new`).
const RESERVED_NAMES: &[&str] = &["new"];

/// Distinguishes concurrent staging directories of one process.
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Offline starter template of a new project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectTemplate {
    /// `README.md` and `.gitignore` only.
    #[default]
    Empty,
    /// Node.js + TypeScript (`tsc`).
    Typescript,
    /// React + Vite + TypeScript.
    React,
    /// Next.js (App Router) + TypeScript.
    Nextjs,
    /// Angular standalone application.
    Angular,
    /// Cargo binary crate.
    Rust,
    /// `pyproject.toml` package with a `src/` layout and pytest tests.
    Python,
}

impl ProjectTemplate {
    /// Every template, in display order.
    pub const ALL: [Self; 7] = [
        Self::Empty,
        Self::Typescript,
        Self::React,
        Self::Nextjs,
        Self::Angular,
        Self::Rust,
        Self::Python,
    ];

    /// Wire name (`empty`, `typescript`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Typescript => "typescript",
            Self::React => "react",
            Self::Nextjs => "nextjs",
            Self::Angular => "angular",
            Self::Rust => "rust",
            Self::Python => "python",
        }
    }

    /// Human-readable label used in generated READMEs.
    fn label(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Typescript => "TypeScript",
            Self::React => "React + Vite",
            Self::Nextjs => "Next.js",
            Self::Angular => "Angular",
            Self::Rust => "Rust",
            Self::Python => "Python",
        }
    }

    /// Parse a wire name (exact, lowercase).
    ///
    /// # Errors
    ///
    /// [`ProjectError::UnknownTemplate`] for anything not in [`Self::ALL`].
    pub fn parse(name: &str) -> Result<Self, ProjectError> {
        Self::ALL
            .into_iter()
            .find(|template| template.as_str() == name)
            .ok_or_else(|| ProjectError::UnknownTemplate(name.to_string()))
    }
}

impl fmt::Display for ProjectTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `POST /v1/repos/new` body (`sace new` builds it).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewProjectRequest {
    /// Project directory name and SACE repo id (`[A-Za-z0-9._-]{1,128}`, no leading `.`).
    pub name: String,
    /// Starter template (default [`ProjectTemplate::Empty`]).
    #[serde(default)]
    pub template: ProjectTemplate,
    /// One-line description written into the README and manifests.
    #[serde(default)]
    pub description: Option<String>,
    /// Also run `git init` in the new project (default `false`: zero Git).
    #[serde(default)]
    pub init_git: bool,
}

/// What `POST /v1/repos/new` created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NewProjectSummary {
    pub repo_id: String,
    pub template: ProjectTemplate,
    /// Canonical project directory (the repo's `repo_root`).
    pub repo_root: String,
    /// Whether `git init` ran.
    pub git: bool,
    pub symbols: usize,
    pub containers: usize,
    /// Root commit at the new repo's `main`.
    pub commit_id: String,
}

/// Why a project could not be created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectError {
    /// The name is not a safe repo id / directory name.
    InvalidName(String),
    /// The description is too long or contains control characters.
    InvalidDescription(String),
    /// No such template.
    UnknownTemplate(String),
    /// The project directory already exists.
    AlreadyExists(PathBuf),
    /// Filesystem failure while scaffolding.
    Io(String),
    /// `git init` failed (only with `init_git`).
    Git(String),
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(name) => write!(
                f,
                "invalid project name `{name}`: it must match [A-Za-z0-9._-]{{1,128}}, not start \
                 with `.` and not be a reserved name"
            ),
            Self::InvalidDescription(why) => write!(f, "invalid description: {why}"),
            Self::UnknownTemplate(name) => {
                let known: Vec<&str> = ProjectTemplate::ALL
                    .iter()
                    .map(|template| template.as_str())
                    .collect();
                write!(
                    f,
                    "unknown template `{name}` (expected one of: {})",
                    known.join(", ")
                )
            }
            Self::AlreadyExists(path) => {
                write!(f, "project directory `{}` already exists", path.display())
            }
            Self::Io(message) => write!(f, "cannot create the project: {message}"),
            Self::Git(message) => write!(f, "git init failed: {message}"),
        }
    }
}

impl std::error::Error for ProjectError {}

/// One generated file: workspace-relative path and contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateFile {
    pub path: &'static str,
    pub contents: String,
}

/// Check a project name: a valid repo id that is not reserved.
///
/// # Errors
///
/// [`ProjectError::InvalidName`].
pub fn validate_project_name(name: &str) -> Result<(), ProjectError> {
    crate::registry::validate_repo_id(name)
        .map_err(|_| ProjectError::InvalidName(name.to_string()))?;
    if RESERVED_NAMES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
    {
        return Err(ProjectError::InvalidName(name.to_string()));
    }
    Ok(())
}

/// Check the whole request (name and description; the template is typed).
///
/// # Errors
///
/// [`ProjectError::InvalidName`] or [`ProjectError::InvalidDescription`].
pub fn validate_request(request: &NewProjectRequest) -> Result<(), ProjectError> {
    validate_project_name(&request.name)?;
    if let Some(description) = &request.description {
        if description.chars().count() > MAX_DESCRIPTION_LEN {
            return Err(ProjectError::InvalidDescription(format!(
                "longer than {MAX_DESCRIPTION_LEN} characters"
            )));
        }
        if description.chars().any(char::is_control) {
            return Err(ProjectError::InvalidDescription(
                "control characters (including newlines) are not allowed".to_string(),
            ));
        }
    }
    Ok(())
}

/// Directory that holds every project under `data_dir`.
pub fn projects_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(PROJECTS_DIR)
}

/// A JSON (and TOML basic) string literal of `text`, quotes included.
fn quoted(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

/// npm package name: lowercase, `[a-z0-9._-]`, not starting with `.` or `_`.
fn npm_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(['.', '_']) {
        format!("app{lower}")
    } else {
        lower
    }
}

/// Cargo package name: `[A-Za-z0-9_-]`, starting with a letter.
fn crate_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c == '.' { '-' } else { c })
        .collect();
    if cleaned.starts_with(|c: char| c.is_ascii_alphabetic()) {
        cleaned
    } else {
        format!("app-{cleaned}")
    }
}

/// Python import name: lowercase identifier, never starting with a digit.
fn module_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.starts_with(|c: char| c.is_ascii_alphabetic()) {
        cleaned
    } else {
        format!("app_{cleaned}")
    }
}

const GITIGNORE_EMPTY: &str = ".DS_Store\n";
const GITIGNORE_NODE: &str = "node_modules/\ndist/\n.DS_Store\n";
const GITIGNORE_NEXT: &str = "node_modules/\n.next/\nout/\nnext-env.d.ts\n.DS_Store\n";
const GITIGNORE_ANGULAR: &str = "node_modules/\ndist/\n.angular/\n.DS_Store\n";
const GITIGNORE_RUST: &str = "/target\n";
const GITIGNORE_PYTHON: &str = "__pycache__/\n*.py[cod]\n.venv/\ndist/\nbuild/\n*.egg-info/\n";

const README: &str = r"# __TITLE__

__DESCRIPTION__

Created with `sace new --template __TEMPLATE__`.
__USAGE__";

const TS_PACKAGE_JSON: &str = r#"{
  "name": "__NPM__",
  "version": "0.1.0",
  "private": true,
  "description": __DESC_JSON__,
  "type": "module",
  "main": "dist/index.js",
  "scripts": {
    "build": "tsc",
    "start": "node dist/index.js"
  },
  "devDependencies": {
    "@types/node": "^22.10.1",
    "typescript": "^5.7.2"
  }
}
"#;

const TS_TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "NodeNext",
    "moduleResolution": "NodeNext",
    "outDir": "dist",
    "rootDir": "src",
    "strict": true,
    "esModuleInterop": true,
    "skipLibCheck": true
  },
  "include": ["src"]
}
"#;

const TS_INDEX: &str = r#"export function greet(name: string): string {
  return `Hello, ${name}!`;
}

console.log(greet("__NAME__"));
"#;

const REACT_PACKAGE_JSON: &str = r#"{
  "name": "__NPM__",
  "version": "0.1.0",
  "private": true,
  "description": __DESC_JSON__,
  "type": "module",
  "scripts": {
    "dev": "vite",
    "build": "tsc -b && vite build",
    "preview": "vite preview"
  },
  "dependencies": {
    "react": "^18.3.1",
    "react-dom": "^18.3.1"
  },
  "devDependencies": {
    "@types/react": "^18.3.12",
    "@types/react-dom": "^18.3.1",
    "@vitejs/plugin-react": "^4.3.4",
    "typescript": "^5.7.2",
    "vite": "^5.4.11"
  }
}
"#;

const REACT_TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2020",
    "lib": ["ES2020", "DOM", "DOM.Iterable"],
    "module": "ESNext",
    "moduleResolution": "bundler",
    "jsx": "react-jsx",
    "strict": true,
    "noEmit": true,
    "skipLibCheck": true
  },
  "include": ["src"]
}
"#;

const REACT_VITE_CONFIG: &str = r#"import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

export default defineConfig({
  plugins: [react()],
});
"#;

const REACT_INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>__NAME__</title>
  </head>
  <body>
    <div id="root"></div>
    <script type="module" src="/src/main.tsx"></script>
  </body>
</html>
"#;

const REACT_MAIN: &str = r#"import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import App from "./App";

const root = document.getElementById("root");
if (root) {
  createRoot(root).render(
    <StrictMode>
      <App />
    </StrictMode>,
  );
}
"#;

const REACT_APP: &str = r"export default function App() {
  return <h1>__NAME__</h1>;
}
";

const NEXT_PACKAGE_JSON: &str = r#"{
  "name": "__NPM__",
  "version": "0.1.0",
  "private": true,
  "description": __DESC_JSON__,
  "scripts": {
    "dev": "next dev",
    "build": "next build",
    "start": "next start"
  },
  "dependencies": {
    "next": "^14.2.18",
    "react": "^18.3.1",
    "react-dom": "^18.3.1"
  },
  "devDependencies": {
    "@types/node": "^22.10.1",
    "@types/react": "^18.3.12",
    "@types/react-dom": "^18.3.1",
    "typescript": "^5.7.2"
  }
}
"#;

const NEXT_TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2017",
    "lib": ["dom", "dom.iterable", "esnext"],
    "allowJs": false,
    "skipLibCheck": true,
    "strict": true,
    "noEmit": true,
    "esModuleInterop": true,
    "module": "esnext",
    "moduleResolution": "bundler",
    "resolveJsonModule": true,
    "isolatedModules": true,
    "jsx": "preserve",
    "incremental": true,
    "plugins": [{ "name": "next" }]
  },
  "include": ["next-env.d.ts", "**/*.ts", "**/*.tsx", ".next/types/**/*.ts"],
  "exclude": ["node_modules"]
}
"#;

const NEXT_CONFIG: &str = r"/** @type {import('next').NextConfig} */
const nextConfig = {};

export default nextConfig;
";

const NEXT_LAYOUT: &str = r#"import type { ReactNode } from "react";

export const metadata = {
  title: "__NAME__",
  description: __DESC_JSON__,
};

export default function RootLayout({ children }: { children: ReactNode }) {
  return (
    <html lang="en">
      <body>{children}</body>
    </html>
  );
}
"#;

const NEXT_PAGE: &str = r"export default function Home() {
  return <h1>__NAME__</h1>;
}
";

const ANGULAR_PACKAGE_JSON: &str = r#"{
  "name": "__NPM__",
  "version": "0.1.0",
  "private": true,
  "description": __DESC_JSON__,
  "scripts": {
    "start": "ng serve",
    "build": "ng build"
  },
  "dependencies": {
    "@angular/common": "^18.2.13",
    "@angular/compiler": "^18.2.13",
    "@angular/core": "^18.2.13",
    "@angular/platform-browser": "^18.2.13",
    "rxjs": "~7.8.1",
    "tslib": "^2.8.1",
    "zone.js": "~0.14.10"
  },
  "devDependencies": {
    "@angular-devkit/build-angular": "^18.2.12",
    "@angular/cli": "^18.2.12",
    "@angular/compiler-cli": "^18.2.13",
    "typescript": "~5.5.4"
  }
}
"#;

const ANGULAR_JSON: &str = r#"{
  "$schema": "./node_modules/@angular/cli/lib/config/schema.json",
  "version": 1,
  "newProjectRoot": "projects",
  "projects": {
    "__NPM__": {
      "projectType": "application",
      "root": "",
      "sourceRoot": "src",
      "prefix": "app",
      "architect": {
        "build": {
          "builder": "@angular-devkit/build-angular:application",
          "options": {
            "outputPath": "dist/__NPM__",
            "index": "src/index.html",
            "browser": "src/main.ts",
            "polyfills": ["zone.js"],
            "tsConfig": "tsconfig.app.json",
            "styles": ["src/styles.css"]
          }
        },
        "serve": {
          "builder": "@angular-devkit/build-angular:dev-server",
          "options": {
            "buildTarget": "__NPM__:build"
          }
        }
      }
    }
  }
}
"#;

const ANGULAR_TSCONFIG: &str = r#"{
  "compileOnSave": false,
  "compilerOptions": {
    "outDir": "./dist/out-tsc",
    "strict": true,
    "skipLibCheck": true,
    "experimentalDecorators": true,
    "moduleResolution": "bundler",
    "importHelpers": true,
    "target": "ES2022",
    "module": "ES2022",
    "lib": ["ES2022", "dom"]
  }
}
"#;

const ANGULAR_TSCONFIG_APP: &str = r#"{
  "extends": "./tsconfig.json",
  "compilerOptions": {
    "outDir": "./out-tsc/app",
    "types": []
  },
  "files": ["src/main.ts"],
  "include": ["src/**/*.d.ts"]
}
"#;

const ANGULAR_INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>__NAME__</title>
    <base href="/" />
    <meta name="viewport" content="width=device-width, initial-scale=1" />
  </head>
  <body>
    <app-root></app-root>
  </body>
</html>
"#;

const ANGULAR_MAIN: &str = r#"import { bootstrapApplication } from "@angular/platform-browser";
import { AppComponent } from "./app/app.component";

bootstrapApplication(AppComponent).catch((err) => console.error(err));
"#;

const ANGULAR_COMPONENT: &str = r#"import { Component } from "@angular/core";

@Component({
  selector: "app-root",
  standalone: true,
  template: "<h1>{{ title }}</h1>",
})
export class AppComponent {
  title = "__NAME__";
}
"#;

const ANGULAR_STYLES: &str = "body {\n  font-family: system-ui, sans-serif;\n}\n";

const RUST_CARGO_TOML: &str = r#"[package]
name = "__CRATE__"
version = "0.1.0"
edition = "2021"
description = __DESC_JSON__

[dependencies]
"#;

const RUST_MAIN: &str = r#"fn greeting(name: &str) -> String {
    format!("Hello, {name}!")
}

fn main() {
    println!("{}", greeting("__NAME__"));
}

#[cfg(test)]
mod tests {
    use super::greeting;

    #[test]
    fn greets_by_name() {
        assert_eq!(greeting("world"), "Hello, world!");
    }
}
"#;

const PYTHON_PYPROJECT: &str = r#"[project]
name = "__NPM__"
version = "0.1.0"
description = __DESC_JSON__
readme = "README.md"
requires-python = ">=3.10"
dependencies = []

[project.scripts]
__MODULE__ = "__MODULE__.__main__:main"

[build-system]
requires = ["hatchling"]
build-backend = "hatchling.build"

[tool.hatch.build.targets.wheel]
packages = ["src/__MODULE__"]
"#;

const PYTHON_INIT: &str = r#""""__NAME__."""

__version__ = "0.1.0"


def greeting(name: str) -> str:
    return f"Hello, {name}!"
"#;

const PYTHON_MAIN: &str = r#"from __MODULE__ import greeting


def main() -> None:
    print(greeting("__NAME__"))


if __name__ == "__main__":
    main()
"#;

const PYTHON_TEST: &str = r#"from __MODULE__ import greeting


def test_greeting() -> None:
    assert greeting("world") == "Hello, world!"
"#;

/// Usage section of the README.
fn usage(template: ProjectTemplate) -> &'static str {
    match template {
        ProjectTemplate::Empty => "",
        ProjectTemplate::Typescript => "\n```sh\nnpm install\nnpm run build\nnpm start\n```\n",
        ProjectTemplate::React | ProjectTemplate::Nextjs => {
            "\n```sh\nnpm install\nnpm run dev\n```\n"
        }
        ProjectTemplate::Angular => "\n```sh\nnpm install\nnpm start\n```\n",
        ProjectTemplate::Rust => "\n```sh\ncargo run\ncargo test\n```\n",
        ProjectTemplate::Python => "\n```sh\npip install -e .\npython -m pytest\n```\n",
    }
}

/// The deterministic files of `template` for project `name` (sorted by path).
pub fn template_files(
    template: ProjectTemplate,
    name: &str,
    description: Option<&str>,
) -> Vec<TemplateFile> {
    let description = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || format!("A new {} project.", template.label()),
            str::to_string,
        );
    let module = module_name(name);
    let render = |text: &str| {
        text.replace("__DESC_JSON__", &quoted(&description))
            .replace("__DESCRIPTION__", &description)
            .replace("__TEMPLATE__", template.as_str())
            .replace("__USAGE__", usage(template))
            .replace("__TITLE__", name)
            .replace("__NPM__", &npm_name(name))
            .replace("__CRATE__", &crate_name(name))
            .replace("__MODULE__", &module)
            .replace("__NAME__", name)
    };
    let mut files: Vec<(&'static str, String)> = vec![("README.md", render(README))];
    let fixed: &[(&'static str, &str)] = match template {
        ProjectTemplate::Empty => &[(".gitignore", GITIGNORE_EMPTY)],
        ProjectTemplate::Typescript => &[
            (".gitignore", GITIGNORE_NODE),
            ("package.json", TS_PACKAGE_JSON),
            ("tsconfig.json", TS_TSCONFIG),
            ("src/index.ts", TS_INDEX),
        ],
        ProjectTemplate::React => &[
            (".gitignore", GITIGNORE_NODE),
            ("package.json", REACT_PACKAGE_JSON),
            ("tsconfig.json", REACT_TSCONFIG),
            ("vite.config.ts", REACT_VITE_CONFIG),
            ("index.html", REACT_INDEX_HTML),
            ("src/main.tsx", REACT_MAIN),
            ("src/App.tsx", REACT_APP),
        ],
        ProjectTemplate::Nextjs => &[
            (".gitignore", GITIGNORE_NEXT),
            ("package.json", NEXT_PACKAGE_JSON),
            ("tsconfig.json", NEXT_TSCONFIG),
            ("next.config.mjs", NEXT_CONFIG),
            ("app/layout.tsx", NEXT_LAYOUT),
            ("app/page.tsx", NEXT_PAGE),
        ],
        ProjectTemplate::Angular => &[
            (".gitignore", GITIGNORE_ANGULAR),
            ("package.json", ANGULAR_PACKAGE_JSON),
            ("angular.json", ANGULAR_JSON),
            ("tsconfig.json", ANGULAR_TSCONFIG),
            ("tsconfig.app.json", ANGULAR_TSCONFIG_APP),
            ("src/index.html", ANGULAR_INDEX_HTML),
            ("src/main.ts", ANGULAR_MAIN),
            ("src/app/app.component.ts", ANGULAR_COMPONENT),
            ("src/styles.css", ANGULAR_STYLES),
        ],
        ProjectTemplate::Rust => &[
            (".gitignore", GITIGNORE_RUST),
            ("Cargo.toml", RUST_CARGO_TOML),
            ("src/main.rs", RUST_MAIN),
        ],
        ProjectTemplate::Python => &[
            (".gitignore", GITIGNORE_PYTHON),
            ("pyproject.toml", PYTHON_PYPROJECT),
            ("src/__init__.py", PYTHON_INIT),
            ("src/__main__.py", PYTHON_MAIN),
            ("tests/test_main.py", PYTHON_TEST),
        ],
    };
    files.extend(fixed.iter().map(|(path, text)| (*path, render(text))));
    files.sort_by(|a, b| a.0.cmp(b.0));
    files
        .into_iter()
        .map(|(path, contents)| TemplateFile { path, contents })
        .collect()
}

/// Final relative path of `file` inside the project (Python sources move under
/// `src/<module>/`).
pub fn scaffold_path(template: ProjectTemplate, name: &str, file: &TemplateFile) -> PathBuf {
    match (template, file.path.strip_prefix("src/")) {
        (ProjectTemplate::Python, Some(rest)) => {
            Path::new("src").join(module_name(name)).join(rest)
        }
        _ => PathBuf::from(file.path),
    }
}

/// Write `files` of `template` under `dir`.
fn write_files(
    dir: &Path,
    template: ProjectTemplate,
    name: &str,
    files: &[TemplateFile],
) -> Result<(), ProjectError> {
    for file in files {
        let path = dir.join(scaffold_path(template, name, file));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| io_error(parent, &e))?;
        }
        fs::write(&path, &file.contents).map_err(|e| io_error(&path, &e))?;
    }
    Ok(())
}

fn io_error(path: &Path, error: &std::io::Error) -> ProjectError {
    ProjectError::Io(format!("{}: {error}", path.display()))
}

/// `git init` (default branch `main`, no commit, no identity needed) in `dir`.
fn git_init(dir: &Path) -> Result<(), ProjectError> {
    let output = sace_host::command("git")
        .args(["-c", "init.defaultBranch=main", "init", "-q"])
        .arg(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| ProjectError::Git(format!("cannot run `git`: {e}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(ProjectError::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

/// Scaffold `request` into `<projects_dir>/<name>` and return its canonical path.
///
/// The files are written into a hidden staging directory (`.<name>.staging-<pid>-<n>`, never a
/// valid project name) that is renamed into place only when complete; any failure removes it.
///
/// # Errors
///
/// [`ProjectError::InvalidName`] / [`ProjectError::InvalidDescription`] for a bad request,
/// [`ProjectError::AlreadyExists`] when the directory exists, [`ProjectError::Io`] /
/// [`ProjectError::Git`] when writing or `git init` fails.
pub fn scaffold_project(
    projects_dir: &Path,
    request: &NewProjectRequest,
) -> Result<PathBuf, ProjectError> {
    validate_request(request)?;
    fs::create_dir_all(projects_dir).map_err(|e| io_error(projects_dir, &e))?;
    let target = projects_dir.join(&request.name);
    if fs::symlink_metadata(&target).is_ok() {
        return Err(ProjectError::AlreadyExists(target));
    }
    let staging = projects_dir.join(format!(
        ".{}.staging-{}-{}",
        request.name,
        std::process::id(),
        STAGING_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if fs::symlink_metadata(&staging).is_ok() {
        fs::remove_dir_all(&staging).map_err(|e| io_error(&staging, &e))?;
    }
    let files = template_files(
        request.template,
        &request.name,
        request.description.as_deref(),
    );
    let built = fs::create_dir(&staging)
        .map_err(|e| io_error(&staging, &e))
        .and_then(|()| write_files(&staging, request.template, &request.name, &files))
        .and_then(|()| {
            if request.init_git {
                git_init(&staging)
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if fs::symlink_metadata(&target).is_ok() {
                return Err(ProjectError::AlreadyExists(target.clone()));
            }
            fs::rename(&staging, &target).map_err(|e| io_error(&target, &e))
        });
    if let Err(error) = built {
        // Best effort: the staging name is hidden and never reused by a valid project.
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    sace_host::canonical_plain(&target).map_err(|e| io_error(&target, &e))
}

/// Remove a project directory created by [`scaffold_project`] (rollback of a failed import).
/// Only a direct child of `projects_dir` named like a project is ever removed.
///
/// # Errors
///
/// [`ProjectError::InvalidName`] for a name that is not a project, [`ProjectError::Io`] when
/// removal fails.
pub fn remove_project(projects_dir: &Path, name: &str) -> Result<(), ProjectError> {
    validate_project_name(name)?;
    let target = projects_dir.join(name);
    match fs::remove_dir_all(&target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(&target, &error)),
    }
}

#[cfg(test)]
mod tests;
