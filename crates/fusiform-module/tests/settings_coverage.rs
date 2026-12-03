use fusiform_module::settings::managed;
use subc_config::settings_coverage;

#[test]
fn settings_headings_match_managed_schema() {
    let declaration = managed::declaration("fusiform.jsonc");
    let page = include_str!("../../../docs/module/fusiform.md");
    let coverage = settings_coverage(&declaration.schema, page).expect("valid settings schema");
    assert!(
        coverage.missing.is_empty() && coverage.unknown.is_empty(),
        "settings headings do not match the managed schema: missing {:?}; unknown {:?}",
        coverage.missing,
        coverage.unknown,
    );
}
