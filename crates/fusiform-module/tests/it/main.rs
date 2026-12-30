// Every integration test of this crate compiles into this one test binary, so
// the crate links and code-signs one executable rather than one per file.
// Each file below stays its own module. A test that needs a process of its own
// (one that sets environment variables, changes the working directory or
// supplies its own main) belongs beside this directory as tests/<name>.rs.
// Scope a run to one file with `cargo test -p fusiform-module --test it <file>::`.

mod adaptive_thinking_coverage;
mod attachment_limits;
mod bootstrap;
mod cache_lifetimes;
mod correct_route;
mod creator_table;
mod credit_billing;
mod curated_document_size;
mod curated_wire;
mod display_names;
mod enrollment;
mod fact_overrides;
mod golden_payload;
mod input_audio_rates;
mod login_methods;
mod manifest_probe;
mod media_catalog;
mod mode_rates;
mod model_type;
mod per_kind_quality;
mod providers_vector;
mod publish_seed;
mod quality_grades_prefix;
mod reasoning_options;
mod request_serving;
mod restart_adoption;
mod route;
mod scope_and_preset;
mod served_corrections;
mod served_history;
mod service_levels;
mod store_fixture;
mod structured_output;
mod temperature;
mod time_windows;
#[cfg(windows)]
mod windows_program_info;
mod wire_claims;
mod wire_fact_table;
mod wire_families;
mod wire_types_decode_the_wire;
