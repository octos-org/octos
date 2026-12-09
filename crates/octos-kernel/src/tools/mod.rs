//! A shell tool and three file tools, for a host that wants the loop to be
//! able to act without bringing tools of its own. Behind the `tools` feature.

mod bash;
mod files;

pub use bash::Bash;
pub use files::{Edit, Read, Write};
