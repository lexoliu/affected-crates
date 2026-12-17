//! The parts of a `Cargo.toml` that can move the oldest toolchain a
//! workspace builds with.

use std::collections::BTreeMap;

use toml::{Table, Value};

/// Every `rust-version` key and every dependency-bearing table entry of the
/// manifest, keyed by its key path, so that layout, comments and unrelated
/// keys drop out of a comparison. `None` when the manifest does not parse.
pub fn floor_inputs(source: &str) -> Option<BTreeMap<Vec<String>, Value>> {
    let table: Table = source.parse().ok()?;
    let mut inputs = BTreeMap::new();
    flatten(Vec::new(), Value::Table(table), &mut inputs);
    inputs.retain(|path, _| moves_floor(path));
    Some(inputs)
}

fn flatten(prefix: Vec<String>, value: Value, out: &mut BTreeMap<Vec<String>, Value>) {
    match value {
        Value::Table(table) => {
            for (key, value) in table {
                let mut path = prefix.clone();
                path.push(key);
                flatten(path, value, out);
            }
        }
        value => {
            out.insert(prefix, value);
        }
    }
}

fn moves_floor(path: &[String]) -> bool {
    let dependency_table = |key: &str| {
        matches!(
            key,
            "dependencies" | "dev-dependencies" | "build-dependencies"
        )
    };
    path.iter().any(|key| key == "rust-version")
        || match path {
            [top, ..] if dependency_table(top) || top == "patch" || top == "replace" => true,
            // `[target.<cfg>.<kind>]` tables carry their own dependencies.
            [top, _, kind, ..] if top == "target" && dependency_table(kind) => true,
            [top, table, ..] => top == "workspace" && table == "dependencies",
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::floor_inputs;

    fn same(base: &str, head: &str) -> bool {
        floor_inputs(base).unwrap() == floor_inputs(head).unwrap()
    }

    #[test]
    fn metadata_and_layout_do_not_move_the_floor() {
        assert!(same(
            "[package]\nname = \"a\"\ndescription = \"x\"\n[dependencies]\nserde = \"1\"\n",
            "# comment\n[package]\nname = \"a\"\ndescription = \"y\"\nkeywords = [\"k\"]\n\n[dependencies]\nserde = \"1\"\n",
        ));
    }

    #[test]
    fn dependency_tables_move_the_floor() {
        let base = "[package]\nname = \"a\"\n";
        for head in [
            "[package]\nname = \"a\"\n[dependencies]\nserde = \"1\"\n",
            "[package]\nname = \"a\"\n[dev-dependencies]\nserde = \"1\"\n",
            "[package]\nname = \"a\"\n[build-dependencies]\ncc = \"1\"\n",
            "[package]\nname = \"a\"\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
            "[package]\nname = \"a\"\n[workspace.dependencies]\nserde = \"1\"\n",
            "[package]\nname = \"a\"\n[patch.crates-io]\nserde = { path = \"serde\" }\n",
        ] {
            assert!(!same(base, head), "{head}");
        }
    }

    #[test]
    fn rust_version_moves_the_floor() {
        assert!(!same(
            "[package]\nname = \"a\"\nrust-version = \"1.80\"\n",
            "[package]\nname = \"a\"\nrust-version = \"1.85\"\n",
        ));
        assert!(!same(
            "[package]\nname = \"a\"\n",
            "[package]\nname = \"a\"\nrust-version.workspace = true\n",
        ));
        assert!(!same(
            "[workspace.package]\nrust-version = \"1.80\"\n",
            "[workspace.package]\nrust-version = \"1.85\"\n",
        ));
    }

    #[test]
    fn unparsable_manifest_has_no_inputs() {
        assert!(floor_inputs("[package\n").is_none());
    }
}
