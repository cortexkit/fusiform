use cortexkit_windows_program_info::{embed, module_name, Program};

fn main() {
    // What Windows shows a person in place of the file's name.
    embed(&Program {
        file: "ck-fusiform",
        description: module_name("fusiform"),
        version: env!("CARGO_PKG_VERSION"),
    });
}
