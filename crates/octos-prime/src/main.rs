//! `octos-prime`: the bare loop as its own binary.

fn main() -> eyre::Result<()> {
    octos_prime::run(std::env::args().skip(1))
}
