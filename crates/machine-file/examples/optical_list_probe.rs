// SPDX-License-Identifier: AGPL-3.0-or-later
//! Host-only sparse optical catalogue measurement; no guest instructions run.
use cpu::Cpu;
fn main() {
    let root = std::env::temp_dir().join(format!("optical-list-probe-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for i in 0..3 {
        std::fs::File::create(root.join(format!("disc{i}.iso")))
            .unwrap()
            .set_len(650 * 1024 * 1024)
            .unwrap();
    }
    std::fs::write(root.join("bios.bin"), vec![0xF4; 32768]).unwrap();
    let inserted = std::env::args().any(|a| a == "--inserted");
    std::fs::write(root.join("machine.toml"), format!("schema=1\n[board]\nmodel='ibm-5170'\n[firmware.bios]\nimage='bios.bin'\n[[card]]\nid='ide-secondary'\nkind='ide'\nport=368\nirq=15\n[[card.drives]]\nchannel='master'\ntype='atapi-cdrom'\nempty={}\nmedia=[{{image='disc0.iso'}},{{image='disc1.iso'}},{{image='disc2.iso'}}]\n", !inserted)).unwrap();
    let start = std::time::Instant::now();
    let options = assembly::AssemblyOptions {
        allow_unlisted_firmware: true,
    };
    let config = machine_file::load_with_options(root.join("machine.toml"), options).unwrap();
    let machine = machine_file::assemble_with_options(&config, options).unwrap();
    eprintln!(
        "load + assembly: {:?}; retired={}",
        start.elapsed(),
        machine.machine.cpu().retired()
    );
    drop(machine);
    drop(config);
    std::fs::remove_dir_all(root).unwrap();
}
