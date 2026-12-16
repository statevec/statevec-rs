//! Prints the source or additive Bank package declaration for one execution revision.
//! Build: cargo build -p statevec --example core_bank_declaration.
//! The revision is the caller's claim; `sv-package verify` loads the
//! packed artifact, configures it and refuses a declaration it does not match.
#[allow(dead_code)]
#[path = "core_bank_additive/schema.rs"]
mod additive;
#[allow(dead_code)]
#[path = "core_bank/schema.rs"]
mod bank;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let (revision, schema) = match &args[1..] {
        [revision] => (revision, bank::registry().identity()),
        [flag, revision] if flag == "--additive" => (revision, additive::registry().identity()),
        _ => panic!("usage: core_bank_declaration [--additive] EXECUTION_REVISION"),
    };
    let declaration = statevec_frame::core_declaration(schema, revision, true).expect("invalid Core revision");
    println!("{}", serde_json::to_string_pretty(&declaration).unwrap());
}
