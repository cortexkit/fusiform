use cortexkit_windows_program_info::{embed, Program};

fn main() {
    // What Windows shows a person in place of the file's name.
    embed(&Program {
        file: "ck-models",
        description: "Model Catalog command",
        version: env!("CARGO_PKG_VERSION"),
    });
}
