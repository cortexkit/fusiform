use std::{fs, path::Path};

#[test]
fn unsafe_code_is_confined_to_allocator() {
    fn scan(dir: &Path, exempt: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                scan(&path, exempt);
            } else if path.extension().is_some_and(|ext| ext == "rs") && path != exempt {
                let source = fs::read_to_string(&path).unwrap();
                for (line, text) in source.lines().enumerate() {
                    // The crate's unsafe_code lint names are not Rust unsafe syntax.
                    assert!(
                        !text
                            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                            .any(|word| word == "unsafe"),
                        "{}:{}: unsafe is reserved for the allocator wrapper",
                        path.display(),
                        line + 1,
                    );
                }
            }
        }
    }

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    scan(&src, &src.join("allocator.rs"));
}
