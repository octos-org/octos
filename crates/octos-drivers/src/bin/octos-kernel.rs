//! `octos-kernel`: the minimal entry as its own binary.
//! `octos --minimal` runs the same code.
fn main() -> eyre::Result<()> {
    octos_drivers::minimal::run(std::env::args().skip(1))
}
