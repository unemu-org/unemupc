// SPDX-License-Identifier: AGPL-3.0-or-later
//! The standalone PC command line; core-contract.md §12.8.

use unemu_core_files::command::{CommandIo, CommandLine};

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut loader = unemupc::StandaloneLoader;
    let mut command = unemupc::PcCommandLine::standalone(&mut loader);
    let code = command.run(
        &args,
        "unemupc",
        &mut CommandIo::new(&mut std::io::stdout(), &mut std::io::stderr()),
    );
    std::process::exit(i32::from(code));
}
