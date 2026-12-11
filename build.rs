fn read(path: &str) -> String {
    println!("cargo:rerun-if-changed={path}");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .replace("\r\n", "\n")
}

fn quoted_after(text: &str, prefix: &str) -> Option<String> {
    let rest = &text[text.find(prefix)? + prefix.len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn vendored_version(dir: &str, name: &str) -> Option<String> {
    let manifest = read(&format!("{dir}/{name}/Cargo.toml"));
    quoted_after(&manifest, &format!("name = \"{name}\"\nversion = \""))
}

/// Cargo silently ignores a `[patch]` whose version no longer matches, which
/// would quietly drop the fixes in `patches/`, so fail the build instead.
/// CI vendors outside the repo and names the folder in `YTM_PATCHED_CRATES`.
fn check_vendored(lock: &str) {
    println!("cargo:rerun-if-env-changed=YTM_PATCHED_CRATES");
    let dir = std::env::var("YTM_PATCHED_CRATES").unwrap_or_else(|_| "vendor".into());
    let slint = quoted_after(lock, "name = \"i-slint-core-macros\"\nversion = \"");
    let wanted = [
        ("i-slint-common", slint.clone()),
        ("i-slint-core", slint.clone()),
        ("i-slint-backend-winit", slint.clone()),
        ("i-slint-renderer-skia", slint),
        (
            "symphonia-format-mkv",
            quoted_after(lock, "name = \"symphonia-format-mkv\"\nversion = \""),
        ),
    ];
    for (name, version) in wanted {
        let vendored = vendored_version(&dir, name);
        if version != vendored {
            panic!(
                "{name} should be {} but {dir}/{name} is {}; run scripts/vendor-patched.ps1",
                version.as_deref().unwrap_or("unknown"),
                vendored.as_deref().unwrap_or("missing"),
            );
        }
        // Version alone misses a vendor/ left from older patches.
        if read(&format!("{dir}/{name}.patch")) != read(&format!("patches/{name}.patch")) {
            panic!("{dir}/{name} was vendored from other patches; run scripts/vendor-patched.ps1");
        }
    }
}

// Keep skia-safe pinned so the hand-verified D3D12MA ABI in d3d12_allocator.rs stays valid.
fn check_skia_safe(lock: &str) {
    let found = quoted_after(lock, "name = \"skia-safe\"\nversion = \"");
    if found.as_deref() != Some("0.157.0") || lock.matches("name = \"skia-safe\"\n").count() != 1 {
        panic!(
            "skia-safe should be 0.157.0 for d3d12_allocator.rs ABI, found {}",
            found.as_deref().unwrap_or("missing"),
        );
    }
}

/// Rust's own strings in each language, as `i18n` looks them up: only those
/// the template says `src/` uses, so Slint's aren't carried twice.
fn bundle_strings() {
    println!("cargo:rerun-if-changed=lang");
    let parse = |path: &str| po::parse(&read(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    let template = parse("lang/lily.pot");
    let mut codes: Vec<String> = std::fs::read_dir("lang")
        .expect("lang/ reads")
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // Sorted, as `read_dir`'s order isn't fixed, for `i18n::NAMES` to follow.
    codes.sort();
    let catalogues: Vec<std::collections::HashMap<String, po::Entry>> = codes
        .iter()
        .map(|code| {
            let entries = parse(&format!("lang/{code}/LC_MESSAGES/lily.po"));
            (entries.into_iter())
                .filter(|e| e.context.is_none() && e.translated())
                .map(|e| (e.id.clone(), e))
                .collect()
        })
        .collect();
    let mut strings = Vec::new();
    let mut plurals = Vec::new();
    let used = |e: &&po::Entry| e.context.is_none() && e.refs.contains("src/");
    for entry in template.iter().filter(used) {
        let found = catalogues.iter().map(|c| c.get(&entry.id));
        if entry.plural.is_some() {
            let forms: Vec<String> = found
                .map(|e| format!("&{:?}", e.map_or(&[][..], |e| &e.strs)))
                .collect();
            let forms = forms.join(", ");
            plurals.push((&entry.id, format!("({:?}, [{forms}])", entry.id)));
        } else {
            let strs: Vec<&str> = found.map(|e| e.map_or("", |e| &e.strs[0])).collect();
            strings.push((&entry.id, format!("({:?}, {strs:?})", entry.id)));
        }
    }
    // By id, for `i18n`'s binary search.
    strings.sort();
    plurals.sort();
    let join = |rows: Vec<(&String, String)>| rows.into_iter().map(|r| r.1).collect::<Vec<_>>();
    let (strings, plurals) = (join(strings), join(plurals));
    let n = codes.len();
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("strings.rs");
    let code = format!(
        "pub const CODES: [&str; {n}] = {codes:?};\n\
         static STRINGS: [(&str, [&str; {n}]); {}] = [{}];\n\
         static PLURALS: [(&str, [&[&str]; {n}]); {}] = [{}];\n",
        strings.len(),
        strings.join(",\n"),
        plurals.len(),
        plurals.join(",\n"),
    );
    std::fs::write(out, code).expect("string tables write");
}

#[path = "src/i18n/po.rs"]
mod po;

fn main() {
    let lock = read("Cargo.lock");
    check_vendored(&lock);
    check_skia_safe(&lock);
    bundle_strings();

    // Delay-load bulky Windows DLLs so we skip mapping them until something actually uses them.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg=/IGNORE:4199");
        for dll in [
            "opengl32.dll",
            "shlwapi.dll",
            "mmdevapi.dll",
            "setupapi.dll",
            "shell32.dll",
            "uiautomationcore.dll",
        ] {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
    }

    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        // One catalogue serves Slint and Rust, so its entries carry no context.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("lang");
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI compiles");

    // winresource doesn't tell Cargo to watch the icon.
    println!("cargo:rerun-if-changed=icons/icon.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("icons/icon.ico")
        .set("FileDescription", "Lily")
        .set("ProductName", "Lily")
        // The segment heap hands freed memory back to Windows more readily.
        .set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
</assembly>"#,
        );
    res.compile().expect("Windows resources compile");
}
