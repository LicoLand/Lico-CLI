fn main() {
    lico_state_machine_codegen::generate_directory("resources/state-machines")
        .expect("compile extension host state machines");
}
