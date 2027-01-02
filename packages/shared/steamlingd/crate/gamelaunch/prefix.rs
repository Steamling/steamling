// steamling-game-launch, the Windows-prefix repairs: links left pointing into another Proton's
// Wine, amd64 CRT DLLs that kill arm64 Wine, and empty library files a power cut left behind.
use super::*;

// CRT DLLs wine's NATIVE arm64 service processes import; an amd64 redist copy of these in the
// prefix kills wineboot/services.exe with c000007b before any game code runs.
const CRT_HEAL_DLLS: [&str; 1] = ["ucrtbase.dll"];

const PE_AMD64: u32 = 0x8664;

fn pe_machine(path: &str) -> Option<u32> {
    use std::os::unix::fs::FileExt;
    let file = fs::File::open(path).ok()?;
    let mut dos = [0; 64];
    file.read_exact_at(&mut dos, 0).ok()?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    let off = u32::from_le_bytes(dos[60..].try_into().ok()?);
    let mut pe = [0; 6];
    file.read_exact_at(&mut pe, off.into()).ok()?;
    (&pe[..4] == b"PE\0\0").then(|| u16::from_le_bytes([pe[4], pe[5]]) as u32)
}

/// Leave the previous file intact on a failed or partial copy.
pub(super) fn copy_into_prefix(src: &str, dst: &str) -> io::Result<()> {
    let tmp = format!("{dst}.{}.tmp", std::process::id());
    let mut input = fs::File::open(src)?;
    let mut output = fs::File::create_new(&tmp)?;
    io::copy(&mut input, &mut output).and_then(|_| fs::rename(&tmp, dst)).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Publish the new link in one rename. The old DLL stays usable until then.
fn replace_link(path: &str, builtin: &str) -> io::Result<()> {
    let tmp = format!("{path}.steamling-{}", std::process::id());
    std::os::unix::fs::symlink(builtin, &tmp)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Proton links a prefix's Wine builtins to absolute paths in its own lib/wine (or lib64/wine):
/// `^/.*/lib(64)?/wine/`.
fn builtin_link(target: &str) -> bool {
    target.starts_with('/')
        && ["/lib/wine/", "/lib64/wine/"]
            .iter()
            .any(|pat| target.match_indices(pat).any(|(i, _)| i >= 1 && !target[1..i].contains('\n')))
}

impl Launch {
    pub(super) fn mend_foreign_builtin_links(&mut self, tool: Option<&str>) -> Result<(), String> {
        // Proton relinks only the builtins its prefix template has, so a DLL that only the Proton
        // a game ran on before shipped stays linked into that Proton's Wine, and the current Wine
        // loads it: after one run on Proton CachyOS, a 32-bit DOSBox game crashed on every launch
        // on Proton 11 loading CachyOS's wpcap.dll. Links under drive_c/windows into another Wine
        // tree are pointed at the running Proton's own library of that name, and go if it has none,
        // unless its template has the same path and relinks it. Such links only appear when the
        // prefix last ran on another Proton, so the walk (thousands of entries: ~15 ms on internal
        // storage, but seconds on a slow SD card holding the prefix, before its metadata is cached)
        // only runs when the Proton changed since the last walk.
        let compat = self.env.get_or("STEAM_COMPAT_DATA_PATH");
        let compat = py::strip(&compat).to_string();
        let Some(tool) = tool.filter(|_| compat.starts_with('/')) else { return Ok(()) };
        let marker = py::pjoin(&compat, ".steamling-last-proton");
        let this_proton = py::realpath(tool);
        if fs::read_to_string(&marker).is_ok_and(|t| py::strip(&t) == this_proton) {
            return Ok(());
        }
        let prefix = py::pjoin(&compat, "pfx");
        let templates: Vec<String> =
            ["default_pfx", "default_pfx_arm64"].iter().map(|n| py::pjoin(tool, &format!("files/share/{n}"))).collect();
        if !templates.iter().any(|t| is_dir(t)) {
            return Ok(()); // Proton builds its template on first run; until then its builtins are unknown
        }
        if is_dir(&py::pjoin(&prefix, "drive_c/windows")) {
            let (moved, dropped) = Self::mend_links_into(&prefix, tool, &templates).map_err(|e| e.to_string())?;
            if moved + dropped > 0 {
                self.log(&format!(
                    "prefix links into another Proton's Wine: {moved} moved to this one, {dropped} removed"
                ));
            }
        }
        // else no prefix yet: this Proton builds it from its own template, with nothing foreign in it.
        let _ = fs::write(&marker, format!("{this_proton}\n"));
        Ok(())
    }

    /// How many links now lead to the running Proton's library, and how many went.
    fn mend_links_into(prefix: &str, tool: &str, templates: &[String]) -> io::Result<(usize, usize)> {
        let own = (format!("{}/", py::normpath(tool)), format!("{}/", py::realpath(tool)));
        // Proton-GE puts a copy in the place of such a link, which .NET's installers can write to and a
        // link they can't. It's left to do that where it finds the library.
        let makes_copies = Self::proton_script(tool).is_some_and(|s| s.contains("def replace_foreign_builtin_links("));
        let host = if is_arm(Some(tool)) { "aarch64-windows" } else { "x86_64-windows" };
        let (mut moved, mut dropped) = (0, 0);
        let mut stack = vec![py::pjoin(prefix, "drive_c/windows")];
        while let Some(top) = stack.pop() {
            for e in fs::read_dir(&top)? {
                let e = e?;
                let kind = e.file_type()?;
                if kind.is_dir() {
                    if let Ok(path) = e.path().into_os_string().into_string() {
                        stack.push(path);
                    }
                }
                if !kind.is_symlink() {
                    continue;
                }
                let Ok(path) = e.path().into_os_string().into_string() else { continue };
                let target = fs::read_link(&path)?;
                let Some(target) = target.to_str() else { continue };
                if !builtin_link(target) || target.starts_with(&own.0) || py::realpath(target).starts_with(&own.1) {
                    continue;
                }
                let rel = py::relpath(&path, prefix);
                if templates.iter().any(|t| lexists(&py::pjoin(t, &rel))) {
                    continue;
                }
                let folder = parent(target);
                let was = name_of(&folder);
                // the 64-bit ones are the host's: ARM's in an ARM Proton and x86's in the others
                let arch = if was == "i386-windows" { was } else { host };
                let ours = ["lib", "lib64"]
                    .iter()
                    .map(|lib| py::pjoin(tool, &format!("files/{lib}/wine/{arch}/{}", name_of(target))))
                    .find(|f| was.ends_with("-windows") && is_file(f));
                if ours.is_some() && makes_copies && arch == was {
                    continue;
                }
                if let Some(ours) = ours {
                    replace_link(&path, &ours).at(&path)?;
                    moved += 1;
                } else {
                    fs::remove_file(&path).at(&path)?;
                    dropped += 1;
                }
            }
        }
        Ok((moved, dropped))
    }

    pub(super) fn heal_arm_prefix(&mut self, tool: Option<&str>) -> Result<(), String> {
        // Steam's first-time setup runs VC-redist installers that plant amd64 CRT DLLs (real
        // files) into the prefix; wine's NATIVE arm64 services then die c000007b at boot, and
        // WINEDLLOVERRIDES=b does not recover. Re-point to the tool's arm64X builtin every launch
        // (verify/updates restore the file; a first launch converges on the second).
        let Some(tool) = tool else { return Ok(()) };
        let compat = self.env.get_or("STEAM_COMPAT_DATA_PATH");
        let compat = py::strip(&compat);
        if !compat.starts_with('/') {
            return Ok(());
        }
        let system32 = py::pjoin(compat, "pfx/drive_c/windows/system32");
        let err = |e: io::Error| e.to_string();
        for name in CRT_HEAL_DLLS {
            let target = py::join(&system32, name);
            let Some(builtin) = arm_dirs(tool).map(|dir| py::join(&dir, name)).find(|p| is_file(p)) else { continue };
            if !fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) || pe_machine(&target) != Some(PE_AMD64) {
                continue;
            }
            let bak = format!("{target}.amd64.bak");
            copy_into_prefix(&target, &bak).map_err(err)?;
            replace_link(&target, &builtin).map_err(err)?;
            self.log(&format!("healed {name} (amd64 redist copy -> arm64 builtin)"));
        }
        Ok(())
    }

    /// Proton copies some of Wine's libraries into the prefix, and an update leaves a file alone that
    /// isn't Wine's: it's one the user put there. So is an empty one to it, which is what's left of a
    /// copy when the handheld goes off before it's on the drive. Then Wine never starts again in that
    /// prefix. Without the empty ones, and the note that says it's done, Proton copies them anew.
    pub(super) fn drop_empty_libraries(&mut self, tool: Option<&str>) -> Result<(), String> {
        let compat = self.env.get_or("STEAM_COMPAT_DATA_PATH");
        let compat = py::strip(&compat);
        if tool.is_none() || !compat.starts_with('/') {
            return Ok(());
        }
        let mut dropped = 0;
        for folder in ["system32", "syswow64"] {
            let folder = py::pjoin(compat, &format!("pfx/drive_c/windows/{folder}"));
            for e in fs::read_dir(&folder).into_iter().flatten().flatten() {
                if !e.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_lowercase();
                let library = [".dll", ".exe", ".drv", ".sys", ".ocx", ".cpl"].iter().any(|end| name.ends_with(end));
                // most are links, and the folder says so without a look at each
                if library && e.metadata().is_ok_and(|m| m.len() == 0) {
                    if dropped == 0 {
                        py::unlink_missing_ok(&py::pjoin(compat, "config_info")).map_err(|e| e.to_string())?;
                    }
                    fs::remove_file(e.path()).map_err(|e| e.to_string())?;
                    dropped += 1;
                }
            }
        }
        if dropped > 0 {
            self.log(&format!("{dropped} empty libraries in the prefix: Proton copies them again"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamelaunch::testkit::*;

    // ------------------------------------------------------------------ prefix links

    struct Links {
        t: Tmp,
        current: String,
        other: String,
        compat: String,
        sys32: String,
        foreign: Vec<&'static str>,
        kept: Vec<&'static str>,
    }

    fn links() -> Links {
        let t = Tmp::new("links");
        let (current, other) = (t.p("current"), t.p("other"));
        for tool in [&current, &other] {
            fs::create_dir_all(format!("{tool}/files/lib/wine/aarch64-windows")).unwrap();
            fs::create_dir_all(format!("{tool}/files/share/default_pfx_arm64/drive_c/windows/system32")).unwrap();
            fs::write(format!("{tool}/proton"), "").unwrap();
        }
        fs::write(format!("{current}/files/share/default_pfx_arm64/drive_c/windows/system32/kernel32.dll"), "")
            .unwrap();
        let compat = t.p("compatdata");
        let sys32 = format!("{compat}/pfx/drive_c/windows/system32");
        fs::create_dir_all(format!("{sys32}/drivers")).unwrap();
        std::os::unix::fs::symlink(&current, t.p("current-link")).unwrap();
        let root = t.0.clone();
        let all = [
            // only another Proton ships these: they go, even when that Proton is gone
            ("wpcap.dll", format!("{other}/files/lib/wine/aarch64-windows/wpcap.dll"), true),
            ("drivers/wdfldr.sys", format!("{root}/removed/files/lib/wine/aarch64-windows/wdfldr.sys"), true),
            ("umu.exe", format!("{root}/old/files/lib64/wine/umu.exe"), true),
            // the running Proton's own link, also through a symlinked path
            ("winepulse.drv", format!("{root}/current-link/files/lib/wine/aarch64-windows/winepulse.drv"), false),
            ("icuuc68.dll", format!("{current}/files/lib/wine/icu/aarch64-windows/icuuc68.dll"), false),
            // in the running Proton's template, so Proton relinks it itself
            ("kernel32.dll", format!("{other}/files/lib/wine/aarch64-windows/kernel32.dll"), false),
            // not a Wine builtin
            ("game.dll", "/opt/somewhere/game.dll".to_string(), false),
        ];
        for (rel, target, _) in &all {
            std::os::unix::fs::symlink(target, format!("{sys32}/{rel}")).unwrap();
        }
        fs::write(format!("{sys32}/native.dll"), "").unwrap();
        let foreign = all.iter().filter(|a| a.2).map(|a| a.0).collect();
        let kept = all.iter().filter(|a| !a.2).map(|a| a.0).collect();
        Links { t, current, other, compat, sys32, foreign, kept }
    }

    impl Links {
        fn run(&self, tool: Option<&str>) {
            launch(&self.t, &[("STEAM_COMPAT_DATA_PATH", &self.compat)]).mend_foreign_builtin_links(tool).unwrap();
        }
        fn present(&self, rel: &str) -> bool {
            lexists(&format!("{}/{rel}", self.sys32))
        }
    }

    #[test]
    fn links_into_another_wine_go() {
        let x = links();
        x.run(Some(&x.current));
        assert!(!x.foreign.iter().any(|r| x.present(r)));
        assert!(x.kept.iter().chain(&["native.dll"]).all(|r| x.present(r)));
    }

    #[test]
    fn links_to_a_library_this_wine_has_too_lead_to_it() {
        let x = links();
        let wine = |tool: &str, rel: &str| format!("{tool}/files/lib/wine/{rel}");
        for rel in ["aarch64-windows/mscorlib.dll", "aarch64-windows/ported.dll", "i386-windows/mscorlib.dll"] {
            fs::create_dir_all(parent(&wine(&x.current, rel))).unwrap();
            fs::write(wine(&x.current, rel), "").unwrap();
        }
        let net = format!("{}/pfx/drive_c/windows/Microsoft.NET", x.compat);
        let put = || {
            for (rel, target) in [
                ("Framework/mscorlib.dll", wine(&x.other, "i386-windows/mscorlib.dll")),
                ("Framework64/mscorlib.dll", wine(&x.other, "aarch64-windows/mscorlib.dll")),
                // an x86 Proton's 64-bit library is ARM's here
                ("Framework64/ported.dll", wine(&x.other, "x86_64-windows/ported.dll")),
            ] {
                let link = format!("{net}/{rel}");
                fs::create_dir_all(parent(&link)).unwrap();
                let _ = fs::remove_file(&link);
                std::os::unix::fs::symlink(target, link).unwrap();
            }
            let _ = fs::remove_file(format!("{}/.steamling-last-proton", x.compat));
        };
        let leads = |rel: &str| fs::read_link(format!("{net}/{rel}")).unwrap().to_string_lossy().into_owned();
        put();
        x.run(Some(&x.current));
        assert_eq!(leads("Framework/mscorlib.dll"), wine(&x.current, "i386-windows/mscorlib.dll"));
        assert_eq!(leads("Framework64/mscorlib.dll"), wine(&x.current, "aarch64-windows/mscorlib.dll"));
        assert_eq!(leads("Framework64/ported.dll"), wine(&x.current, "aarch64-windows/ported.dll"));
        // Proton-GE makes copies, but only from a folder of the same name
        fs::write(format!("{}/proton", x.current), "    def replace_foreign_builtin_links(self):\n").unwrap();
        put();
        x.run(Some(&x.current));
        assert_eq!(leads("Framework/mscorlib.dll"), wine(&x.other, "i386-windows/mscorlib.dll"));
        assert_eq!(leads("Framework64/ported.dll"), wine(&x.current, "aarch64-windows/ported.dll"));
        assert!(!x.foreign.iter().any(|r| x.present(r)));
    }

    #[test]
    fn the_prefix_is_walked_only_when_the_proton_changed() {
        let x = links();
        x.run(Some(&x.current));
        std::os::unix::fs::symlink(
            x.t.p("third/files/lib/wine/aarch64-windows/x.dll"),
            format!("{}/late.dll", x.sys32),
        )
        .unwrap();
        x.run(Some(&x.current));
        assert!(x.present("late.dll"));
        x.run(Some(&x.other));
        assert!(!x.present("late.dll"));
    }

    #[test]
    fn prefixes_and_protons_not_ready_are_left_alone() {
        let x = links();
        x.run(None);
        assert!(x.present("wpcap.dll"));
        fs::remove_dir_all(x.t.p("current/files/share/default_pfx_arm64")).unwrap();
        x.run(Some(&x.current));
        assert!(x.present("wpcap.dll"));
        // a prefix not made yet only records the Proton
        let x = links();
        fs::remove_dir_all(format!("{}/pfx", x.compat)).unwrap();
        x.run(Some(&x.current));
        assert_eq!(
            py::strip(&fs::read_to_string(format!("{}/.steamling-last-proton", x.compat)).unwrap()),
            py::realpath(&x.current)
        );
    }

    #[test]
    fn arm_repair_checks_the_header_and_keeps_the_original_on_failure() {
        let t = Tmp::new("arm-lib64");
        let tool = t.mkdir("tool");
        let builtin = t.write("tool/files/lib64/wine/aarch64-windows/ucrtbase.dll", "arm");
        assert!(is_arm(Some(&tool)));
        let compat = t.mkdir("compat");
        let target = t.write("compat/pfx/drive_c/windows/system32/ucrtbase.dll", "mine");
        let mut l = launch(&t, &[("STEAM_COMPAT_DATA_PATH", &compat)]);
        let mut pe = vec![0u8; 5006];
        pe[..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&5000u32.to_le_bytes());
        pe[5004..].copy_from_slice(&0x8664u16.to_le_bytes());
        fs::write(&target, &pe).unwrap();
        l.heal_arm_prefix(Some(&tool)).unwrap();
        assert!(!is_symlink(&target));
        pe[5000..5004].copy_from_slice(b"PE\0\0");
        fs::write(&target, &pe).unwrap();
        let occupied = format!("{target}.steamling-{}", std::process::id());
        fs::write(&occupied, "busy").unwrap();
        assert!(l.heal_arm_prefix(Some(&tool)).is_err());
        assert_eq!(fs::read(&target).unwrap(), pe);
        fs::remove_file(occupied).unwrap();
        l.heal_arm_prefix(Some(&tool)).unwrap();
        assert_eq!(fs::read_link(&target).unwrap(), Path::new(&builtin));
        assert_eq!(fs::read(format!("{target}.amd64.bak")).unwrap(), pe);
    }

    #[test]
    fn empty_libraries_are_copied_again() {
        let t = Tmp::new("empty");
        let compat = t.mkdir("compat");
        t.write("compat/config_info", "11.0-100");
        let empty = t.write("compat/pfx/drive_c/windows/system32/ucrtbase.dll", "");
        let data = t.write("compat/pfx/drive_c/windows/system32/.keep", "");
        let whole = t.write("compat/pfx/drive_c/windows/syswow64/ucrtbase.dll", "MZ");
        let link = t.p("compat/pfx/drive_c/windows/syswow64/d3d9.dll");
        std::os::unix::fs::symlink(&empty, &link).unwrap();
        let run = || launch(&t, &[("STEAM_COMPAT_DATA_PATH", &compat)]).drop_empty_libraries(Some("/proton")).unwrap();
        run();
        assert!(!lexists(&empty) && lexists(&data) && lexists(&whole) && lexists(&link));
        assert!(!lexists(&t.p("compat/config_info")));
        // nothing to do: Proton isn't made to go through it all again
        t.write("compat/config_info", "11.0-100");
        run();
        assert!(lexists(&t.p("compat/config_info")));
    }
}
