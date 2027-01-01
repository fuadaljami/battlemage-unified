use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use larp_pe::implib::ImportLibrary;
use larp_pe::{ImageInfo, layout};

pub fn run(file: &Path, list_imports: bool, list_exports: bool) -> Result<()> {
    let data = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let info = ImageInfo::parse(&data).with_context(|| format!("parsing {}", file.display()))?;

    larp_core::out::println!("file           {}", file.display());
    larp_core::out::println!("blake3         {}", blake3::hash(&data).to_hex());
    if let Some(cv) = &info.codeview {
        larp_core::out::println!("pdb            {}  (key {})", cv.pdb_path, cv.symbol_key());
    }
    larp_core::out::println!(
        "kind           {}",
        if info.is_dll() { "dll" } else { "exe" }
    );
    larp_core::out::println!(
        "subsystem      {} ({})",
        info.subsystem,
        info.subsystem_name()
    );
    larp_core::out::println!(
        "image base     {:#x}  size {:#x}",
        info.image_base, info.size_of_image
    );
    larp_core::out::println!("entry rva      {:#x}", info.entry_rva);
    larp_core::out::println!(
        "stack          reserve {:#x} commit {:#x}",
        info.stack_reserve, info.stack_commit
    );
    larp_core::out::println!(
        "dll flags      {:#06x}{}",
        info.dll_characteristics,
        dll_flags(info.dll_characteristics)
    );
    larp_core::out::println!(
        "relocations    {}   exception table {}   load config {}",
        yes(info.has_relocations),
        yes(info.has_exception_table),
        yes(info.has_load_config)
    );
    if let Some(tls) = &info.tls {
        larp_core::out::println!("tls            {} callback(s)", tls.callback_rvas.len());
    }

    larp_core::out::println!("\nsections");
    for s in &info.sections {
        larp_core::out::println!(
            "  {:<8} rva {:#010x} vsize {:#010x} raw {:#010x} flags {:#010x}",
            s.name.trim_end_matches('\0'),
            s.rva,
            s.virtual_size,
            s.file_size,
            s.characteristics
        );
    }

    larp_core::out::println!(
        "\nimports        {} functions from {} DLLs",
        info.import_count(),
        info.imports.len()
    );
    for m in &info.imports {
        larp_core::out::println!("  {:<48} {:>5}", m.dll, m.entries.len());
        if list_imports {
            for e in &m.entries {
                larp_core::out::println!("      {}", e.symbol);
            }
        }
    }
    if !info.delay_imports.is_empty() {
        larp_core::out::println!("\ndelay-load imports");
        for m in &info.delay_imports {
            larp_core::out::println!("  {:<48} {:>5}", m.dll, m.entries.len());
            if list_imports {
                for e in &m.entries {
                    larp_core::out::println!("      {}", e.symbol);
                }
            }
        }
    }

    larp_core::out::println!("\nexports        {}", info.exports.len());
    if list_exports {
        for e in &info.exports {
            let name = e.name.as_deref().unwrap_or("(by ordinal)");
            match (&e.rva, &e.forward) {
                (_, Some(fwd)) => larp_core::out::println!("  {:>5}  {name} -> {fwd}", e.ordinal),
                (Some(rva), _) => larp_core::out::println!("  {:>5}  {name}  {rva:#x}", e.ordinal),
                _ => larp_core::out::println!("  {:>5}  {name}", e.ordinal),
            }
        }
    }
    Ok(())
}

pub fn lib_exports(lib: &Path, list: bool) -> Result<()> {
    let data = std::fs::read(lib).with_context(|| format!("reading {}", lib.display()))?;
    let parsed =
        ImportLibrary::parse(&data).with_context(|| format!("parsing {}", lib.display()))?;
    let mut by_dll: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for i in &parsed.imports {
        by_dll
            .entry(i.dll.to_ascii_lowercase())
            .or_default()
            .push(i.export.to_string());
    }
    larp_core::out::println!(
        "{} exports from {} DLLs ({} other members)",
        parsed.imports.len(),
        by_dll.len(),
        parsed.other_members
    );
    for (dll, names) in &by_dll {
        larp_core::out::println!("{dll:<60} {:>5}", names.len());
        if list {
            for n in names {
                larp_core::out::println!("    {n}");
            }
        }
    }
    Ok(())
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn dll_flags(v: u16) -> String {
    use layout::dll_flags::*;
    let names = [
        (HIGH_ENTROPY_VA, "high-entropy-va"),
        (DYNAMIC_BASE, "dynamic-base"),
        (FORCE_INTEGRITY, "force-integrity"),
        (NX_COMPAT, "nx"),
        (APPCONTAINER, "appcontainer"),
        (GUARD_CF, "cfg"),
    ];
    let set: Vec<_> = names
        .iter()
        .filter(|(f, _)| v & f != 0)
        .map(|(_, n)| *n)
        .collect();
    if set.is_empty() {
        String::new()
    } else {
        format!("  ({})", set.join(", "))
    }
}
