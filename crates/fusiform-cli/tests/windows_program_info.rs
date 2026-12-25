#![cfg(windows)]

use cortexkit_windows_program_info::{check_program, Program};

#[test]
fn windows_shows_the_programs_name_version_and_icon() {
    check_program(
        env!("CARGO_BIN_EXE_ck-models").as_ref(),
        &Program {
            file: "ck-models",
            description: "Model Catalog command",
            version: env!("CARGO_PKG_VERSION"),
        },
    )
    .unwrap_or_else(|wrong| panic!("{wrong}"));
}
