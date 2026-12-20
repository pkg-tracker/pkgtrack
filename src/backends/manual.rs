//! Apps installed by hand: a menu entry whose program no package manager
//! owns and that isn't an AppImage, Flatpak or Snap. Typical sources are
//! `install.sh` scripts, `make install` and unpacked tarballs.
use super::appimage::{appimage_of, canonical, parse_desktop, refresh_menus};
use super::{run, which};
use crate::model::{birth_time, Details, Kind, Package, Source};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

/// Menu folders where hand-installed apps put their launchers: the user's
/// own, and /usr/local (never /usr/share, which belongs to packages).
fn menu_dirs() -> Vec<PathBuf> {
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("{}/.local/share", home()));
    [format!("{data_home}/applications"), "/usr/local/share/applications".into()]
        .into_iter()
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .collect()
}

fn desktop_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in menu_dirs() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "desktop") && p.is_file() {
                out.push(p);
            }
        }
    }
    out
}

/// Program a launcher starts, as an absolute path, if it's a plain program
/// (not a wrapper such as flatpak, snap or a shell command).
fn program_of(f: &BTreeMap<String, String>) -> Option<String> {
    let exec = f.get("Exec")?;
    let mut parts = exec.split_whitespace().skip_while(|p| *p == "env" || (p.contains('=') && !p.starts_with('/')));
    let prog = parts.next()?.trim_matches('"').trim_matches('\'');
    const WRAPPERS: [&str; 12] =
        ["flatpak", "snap", "sh", "bash", "dash", "zsh", "python", "python3", "java", "gtk-launch", "xdg-open", "appimage-run"];
    let base = Path::new(prog).file_name()?.to_string_lossy().into_owned();
    if WRAPPERS.contains(&base.as_str()) {
        return None;
    }
    let path = if prog.starts_with('/') {
        PathBuf::from(prog)
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(prog)).find(|p| p.is_file())?
    };
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

/// Places that belong to Snap, Flatpak or AppImage mounts.
fn managed_elsewhere(path: &str) -> bool {
    let h = home();
    ["/snap/", "/var/lib/snapd/", "/var/lib/flatpak/", "/tmp/", "/usr/share/"].iter().any(|p| path.starts_with(p))
        || path.starts_with(&format!("{h}/.local/share/flatpak/"))
}

/// Does a package manager own this file?
fn owned_by_package(path: &str) -> bool {
    if which("dpkg") {
        // dpkg knows /bin/x as /usr/bin/x and the other way round.
        let alt = path.strip_prefix("/usr").map(String::from).unwrap_or_else(|| format!("/usr{path}"));
        return [path, alt.as_str()].iter().any(|p| run("dpkg", &["-S", p], &[]).is_ok());
    }
    if which("rpm") {
        return run("rpm", &["-qf", path], &[]).is_ok();
    }
    if which("pacman") {
        return run("pacman", &["-Qoq", path], &[]).is_ok();
    }
    false
}

/// A program in the user's home folder (removable without a password).
fn in_home(path: &str) -> bool {
    let h = home();
    !h.is_empty() && path.starts_with(&format!("{h}/"))
}

/// Where `make install` and similar put things for all users. Distribution
/// packages never install here.
const LOCAL: &str = "/usr/local";

/// Is this program directly in a shared bin folder under `root`?
fn in_system_bin(real: &str, root: &str) -> bool {
    Path::new(real).parent().is_some_and(|p| ["bin", "sbin", "games"].iter().any(|b| p == Path::new(root).join(b)))
}

/// Is this program directly in one of the user's own bin folders?
fn in_user_bin(real: &str) -> bool {
    let h = home();
    in_home(real) && Path::new(real).parent().is_some_and(|p| p == Path::new(&h).join(".local/bin") || p == Path::new(&h).join("bin"))
}

/// Why Package Tracker won't remove this app itself, if it won't. Only
/// programs directly in the user's own bin folders or in /usr/local's, and
/// apps with a folder of their own in the user's home, are removed.
fn cant_remove(pkg: &Package) -> Option<String> {
    if pkg.source != Source::Manual {
        return None;
    }
    let real = canonical(&pkg.id);
    if in_user_bin(&real) {
        return None;
    }
    if in_system_bin(&real, LOCAL) {
        // Without a launcher installed next to it, this may be a shared tool
        // (say, node) that a launcher the user wrote merely starts.
        if launchers(pkg).iter().any(|l| l.starts_with("/usr/local/share/applications/")) {
            return None;
        }
        return Some(format!(
            "Only a menu entry of your own starts {real}, so other things may use that program too. \
             Remove it the way you installed it."
        ));
    }
    app_folder(pkg).err()
}

/// Folders that hold many unrelated things, whatever an app is called.
const SHARED_FOLDERS: [&str; 21] = [
    "apps", "applications", "bin", "code", "desktop", "dev", "documents", "downloads", "games", "lib", "music", "opt",
    "pictures", "programs", "projects", "public", "share", "software", "src", "tools", "videos",
];

/// Lowercase letters and digits only, to compare folder and app names.
fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// The folder in the user's home that belongs to this app alone, or why there
/// is none that can safely be removed as a whole.
fn app_folder(pkg: &Package) -> std::result::Result<PathBuf, String> {
    let real = canonical(&pkg.id);
    let others: Vec<String> = desktop_files()
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|raw| {
            let f = parse_desktop(&raw);
            appimage_of(&f).or_else(|| program_of(&f))
        })
        .map(|p| canonical(&p))
        .filter(|p| *p != real)
        .collect();
    folder_of(&real, &pkg.name, Path::new(&home()), &others)
}

fn folder_of(real: &str, name: &str, home: &Path, others: &[String]) -> std::result::Result<PathBuf, String> {
    let program = Path::new(real);
    let parent = program.parent().unwrap_or(Path::new("/"));
    if home.as_os_str().is_empty() || !program.starts_with(home) {
        return Err(format!(
            "It was installed for all users ({real}) and has other files Package Tracker can't identify. \
             Remove it with its own uninstaller, or the way you installed it."
        ));
    }
    let dir = if parent.file_name().is_some_and(|n| n == "bin") { parent.parent().unwrap_or(parent) } else { parent };
    let shown = dir.display();
    let folder = plain(&dir.file_name().unwrap_or_default().to_string_lossy());
    // The folder must be named after the app; otherwise it may hold anything.
    let named_after = [plain(name), plain(&program.file_stem().unwrap_or_default().to_string_lossy())]
        .iter()
        .any(|n| n.len() >= 3 && folder.len() >= 3 && (folder.contains(n.as_str()) || n.contains(&folder)));
    if dir == home || !dir.starts_with(home) || SHARED_FOLDERS.contains(&folder.as_str()) || !named_after {
        return Err(format!(
            "Its program is {real}, in a folder that may hold other things too. Remove it the way you installed it."
        ));
    }
    if dir.join(".git").exists() {
        return Err(format!("{shown} is a source code project (it has a .git folder), so it is left alone."));
    }
    if let Some(o) = others.iter().find(|o| Path::new(o).starts_with(dir)) {
        return Err(format!("Another app runs from the same folder ({o}). Remove it the way you installed it."));
    }
    Ok(dir.to_path_buf())
}

/// The app's own uninstaller, in its folder or one above it (Qt's
/// MaintenanceTool is in ~/Qt, its apps in ~/Qt/Tools/…).
fn own_uninstaller(dir: &Path, home: &Path) -> Option<PathBuf> {
    dir.ancestors().take_while(|d| *d != home && d.starts_with(home)).find_map(|d| {
        std::fs::read_dir(d).ok()?.flatten().map(|e| e.path()).find(|p| {
            use std::os::unix::fs::PermissionsExt;
            let n = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            (n.contains("uninstall") || n == "maintenancetool")
                && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// What the user should know before the app's whole folder goes to the Trash.
fn folder_warning(dir: &Path) -> String {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let more = names.len().saturating_sub(10);
    names.truncate(10);
    let mut w = format!(
        "The whole folder {} will be moved to the Trash, including any settings or files of yours in it. It contains: {}{}.",
        dir.display(),
        names.join(", "),
        if more > 0 { format!(" and {more} more") } else { String::new() }
    );
    if let Some(u) = own_uninstaller(dir, Path::new(&home())) {
        w.push_str(&format!(" It seems to have its own uninstaller, which is the better way: {}.", u.display()));
    }
    w
}

/// Files of an app installed for all users, which are deleted with the
/// administrator password. Empty for apps in the home folder and for apps
/// Package Tracker won't remove.
pub fn system_files(pkg: &Package) -> Vec<String> {
    let real = canonical(&pkg.id);
    if cant_remove(pkg).is_some() || !in_system_bin(&real, LOCAL) {
        return Vec::new();
    }
    let others: Vec<String> = desktop_files()
        .iter()
        .filter(|p| !launchers(pkg).contains(&p.to_string_lossy().into_owned()))
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|raw| program_of(&parse_desktop(&raw)))
        .map(|p| canonical(&p))
        .collect();
    let files = files_under(pkg, LOCAL, &others);
    let owned = packaged(&files);
    files.into_iter().filter(|f| !owned.contains(f)).collect()
}

/// Which of these files a package manager owns.
pub(crate) fn packaged(files: &[String]) -> BTreeSet<String> {
    if which("dpkg") {
        // One call for all of them; exit code 1 means some aren't owned.
        let mut args = vec!["-S"];
        args.extend(files.iter().map(String::as_str));
        let out = run("dpkg", &args, &[1]).unwrap_or_default();
        return out.lines().filter_map(|l| l.split_once(": ")).map(|(_, f)| f.to_string()).collect();
    }
    files.iter().filter(|f| owned_by_package(f)).cloned().collect()
}

/// The app's files under `root`, found by its exact names: program, launcher,
/// AppStream data, icon, translations, manual page, and companion programs.
/// `others` are programs of other apps, which are never companions.
fn files_under(pkg: &Package, root: &str, others: &[String]) -> Vec<String> {
    let real = canonical(&pkg.id);
    let root = Path::new(root);
    let mut found = vec![PathBuf::from(&real), PathBuf::from(&pkg.id)];
    let names: BTreeSet<String> =
        [&real, &pkg.id].iter().filter_map(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().into_owned()).collect();

    // Companions (HandBrakeCLI next to HandBrake's ghb): named after the app
    // and written by the same install.
    let mtime = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
    let title = pkg.name.replace(' ', "").to_lowercase();
    if let (true, Some(dir), Some(t)) = (title.len() >= 4, Path::new(&real).parent(), mtime(Path::new(&real))) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            let same_install = mtime(&p).is_some_and(|o| {
                o.duration_since(t).or_else(|_| t.duration_since(o)).is_ok_and(|d| d.as_secs() <= 120)
            });
            if same_install
                && e.file_name().to_string_lossy().to_lowercase().starts_with(&title)
                && !others.contains(&canonical(&p.to_string_lossy()))
            {
                found.push(p);
            }
        }
    }

    let share = root.join("share");
    let ls = launchers(pkg);
    for l in &ls {
        let path = Path::new(l);
        if !path.starts_with(&share) {
            continue;
        }
        if let Some(stem) = path.file_stem().map(|s| s.to_string_lossy()) {
            for f in [format!("metainfo/{stem}.metainfo.xml"), format!("metainfo/{stem}.appdata.xml"), format!("appdata/{stem}.appdata.xml")] {
                found.push(share.join(f));
            }
        }
        if let Some(icon) = std::fs::read_to_string(path).ok().and_then(|r| parse_desktop(&r).get("Icon").cloned()) {
            found.extend(own_icons(&icon, &share.join("icons"), &ls));
            found.extend(own_icons(&icon, &share.join("pixmaps"), &ls));
        }
        found.push(path.to_path_buf());
    }
    for n in &names {
        for e in std::fs::read_dir(share.join("locale")).into_iter().flatten().flatten() {
            found.push(e.path().join(format!("LC_MESSAGES/{n}.mo")));
        }
        for man in ["share/man/man1", "man/man1"] {
            found.push(root.join(man).join(format!("{n}.1")));
            found.push(root.join(man).join(format!("{n}.1.gz")));
        }
    }

    // Only files and links that really are under `root`: never folders, and
    // nothing reached through a linked folder.
    let real_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut seen = BTreeSet::new();
    found
        .into_iter()
        .filter(|p| p.starts_with(root))
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir()))
        .filter(|p| p.parent().and_then(|d| std::fs::canonicalize(d).ok()).is_some_and(|d| d.starts_with(&real_root)))
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// The file list for a confirmation, with translations counted, not listed.
pub fn describe_files(files: &[String]) -> String {
    let (mo, mut shown): (Vec<String>, Vec<String>) = files.iter().cloned().partition(|f| f.ends_with(".mo"));
    if !mo.is_empty() {
        shown.push(format!("{} translation file(s) in /usr/local/share/locale", mo.len()));
    }
    shown.join(", ")
}

fn remove_system(pkg: &Package) -> Result<String> {
    let files = system_files(pkg);
    if files.is_empty() {
        bail!("No files of {} were found to remove.", pkg.name);
    }
    let mut args = vec!["rm", "-f", "-v", "--"];
    args.extend(files.iter().map(String::as_str));
    super::run_privileged(&args)?;
    let mut touched = BTreeSet::new();
    for l in launchers(pkg) {
        let path = Path::new(&l);
        if in_home(&l) {
            let _ = std::fs::remove_file(path);
        }
        touched.extend(path.parent().map(Path::to_path_buf));
    }
    refresh_menus(&touched);
    Ok(format!("{} was removed ({} files). Its settings in your home folder were kept.", pkg.name, files.len()))
}

pub fn list() -> Result<Vec<Package>> {
    let mut v: Vec<Package> = Vec::new();
    for p in desktop_files() {
        let Ok(raw) = std::fs::read_to_string(&p) else { continue };
        let f = parse_desktop(&raw);
        let flag = |k: &str| f.get(k).is_some_and(|v| v == "true");
        if f.get("Type").is_some_and(|t| t != "Application") || flag("Hidden") || flag("NoDisplay") {
            continue;
        }
        if appimage_of(&f).is_some() {
            continue;
        }
        let Some(prog) = program_of(&f) else { continue };
        let real = canonical(&prog);
        if managed_elsewhere(&real) || crate::backends::appimage::is_appimage_file(&real) {
            continue;
        }
        let launcher = p.to_string_lossy().into_owned();
        if let Some(x) = v.iter_mut().find(|x| canonical(&x.id) == real) {
            x.extra.push('\t');
            x.extra.push_str(&launcher);
            continue;
        }
        // A user's edited copy of a packaged app's launcher is not a new app.
        if !in_home(&real) && owned_by_package(&real) {
            continue;
        }
        v.push(Package {
            name: f.get("Name").cloned().unwrap_or_else(|| Path::new(&prog).file_name().unwrap().to_string_lossy().into_owned()),
            version: String::new(),
            source: Source::Manual,
            summary: f.get("Comment").cloned().filter(|c| !c.is_empty()).unwrap_or_else(|| "Installed by hand".into()),
            size_bytes: std::fs::metadata(&real).ok().map(|m| m.len()),
            kind: Kind::App,
            protected: false,
            extra: launcher,
            new_version: None,
            telemetry: None,
            installed_at: birth_time(&real),
            id: prog,
        });
    }
    Ok(v)
}

fn launchers(pkg: &Package) -> Vec<String> {
    pkg.extra.split('\t').filter(|l| !l.is_empty()).map(String::from).collect()
}

pub fn details(pkg: &Package) -> Details {
    let mut d = Details::default();
    d.location.push(pkg.id.clone());
    let real = canonical(&pkg.id);
    if real != pkg.id {
        d.location.push(real.clone());
    }
    d.location.extend(launchers(pkg));
    d.running = crate::procs::running_from_files(&[pkg.id.clone(), real]);
    d.blocked = cant_remove(pkg);
    if d.blocked.is_none() {
        d.delete_files = system_files(pkg);
        if !d.delete_files.is_empty() {
            d.remove_warning = Some(
                "No package manager tracks this app, so its files were found by name. Check the list: they are deleted \
                 permanently (not moved to the Trash), and some files may be left behind."
                    .into(),
            );
        } else if !in_user_bin(&canonical(&pkg.id)) {
            d.remove_warning = app_folder(pkg).ok().map(|f| folder_warning(&f));
        }
    }
    d.info.push(("Type".into(), "Installed by hand (not from a package manager, AppImage, Flatpak or Snap)".into()));
    d.info.push(("Updates".into(), "Not updated automatically. Update it the same way you installed it.".into()));
    d
}

/// Icon files the app installed into the icon folder `dir` under its own
/// name, unless another remaining launcher uses the same icon.
fn own_icons(icon: &str, dir: &Path, keep_launchers: &[String]) -> Vec<PathBuf> {
    if icon.starts_with('/') {
        return if Path::new(icon).starts_with(dir) { vec![PathBuf::from(icon)] } else { Vec::new() };
    }
    if icon.is_empty() || icon.contains('/') {
        return Vec::new();
    }
    let shared = desktop_files().iter().any(|p| {
        !keep_launchers.contains(&p.to_string_lossy().into_owned())
            && std::fs::read_to_string(p).map(|r| parse_desktop(&r).get("Icon").is_some_and(|i| i == icon)).unwrap_or(false)
    });
    if shared {
        return Vec::new();
    }
    let mut out = Vec::new();
    fn walk(dir: &Path, name: &str, depth: u8, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && depth > 0 {
                walk(&p, name, depth - 1, out);
            } else if p.file_stem().is_some_and(|s| s == name) {
                out.push(p);
            }
        }
    }
    walk(dir, icon, 5, &mut out);
    out
}

pub fn remove(pkg: &Package) -> Result<String> {
    let real = canonical(&pkg.id);
    if let Some(why) = cant_remove(pkg) {
        bail!("Package Tracker can't remove {} for you. {why}", pkg.name);
    }
    if in_system_bin(&real, LOCAL) {
        return remove_system(pkg);
    }
    let mut ls = launchers(pkg);
    let folder = if in_user_bin(&real) { None } else { Some(app_folder(pkg).map_err(|why| anyhow::anyhow!(why))?) };
    if folder.is_some() {
        // Hidden launchers (link handlers) of the same program go too.
        for p in desktop_files() {
            let l = p.to_string_lossy().into_owned();
            let same = std::fs::read_to_string(&p).ok().and_then(|r| program_of(&parse_desktop(&r))).is_some_and(|x| canonical(&x) == real);
            if same && !ls.contains(&l) {
                ls.push(l);
            }
        }
    }
    let target = folder.as_ref().map_or_else(|| real.clone(), |f| f.to_string_lossy().into_owned());
    let user_icons = PathBuf::from(format!("{}/.local/share/icons", home()));
    let trashed = Command::new("gio").args(["trash", &target]).status().map(|s| s.success()).unwrap_or(false);
    if !trashed {
        // A whole folder is only ever moved to the Trash, never deleted for good.
        if folder.is_some() {
            bail!("{target} could not be moved to the Trash, so nothing was removed.");
        }
        std::fs::remove_file(&real).with_context(|| format!("could not remove {real}"))?;
    }
    // A link to it (e.g. ~/.local/bin/app → ~/opt/app/app) goes too.
    if pkg.id != real && std::fs::symlink_metadata(&pkg.id).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = std::fs::remove_file(&pkg.id);
    }
    let mut touched = BTreeSet::new();
    let mut removed = 0;
    let metainfo = format!("{}/.local/share/metainfo", home());
    for l in &ls {
        let path = Path::new(l);
        if let Ok(raw) = std::fs::read_to_string(path) {
            if let Some(icon) = parse_desktop(&raw).get("Icon") {
                for i in own_icons(icon, &user_icons, &ls) {
                    let _ = std::fs::remove_file(i);
                }
            }
        }
        if let Some(stem) = path.file_stem() {
            let _ = std::fs::remove_file(format!("{metainfo}/{}.metainfo.xml", stem.to_string_lossy()));
        }
        if let Some(d) = path.parent() {
            touched.insert(d.to_path_buf());
        }
        if std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    refresh_menus(&touched);
    Ok(format!(
        "{} was removed{}{}. Its settings in your home folder were kept.",
        pkg.name,
        match (&folder, trashed) {
            (Some(f), _) => format!(" ({} is in the Trash)", f.display()),
            (None, true) => " (the program file is in the Trash)".into(),
            (None, false) => String::new(),
        },
        match removed {
            0 => String::new(),
            1 => ", with its menu entry".into(),
            n => format!(", with its {n} menu entries"),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_the_apps_own_files() {
        let root = std::env::temp_dir().join(format!("pkgtrack-manual-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let put = |f: &str, body: &str| {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
            p.to_string_lossy().into_owned()
        };
        let id = put("bin/ghb", "x");
        let launcher = put("share/applications/fr.hb.desktop", "[Desktop Entry]\nName=HandBrake\nExec=ghb\nIcon=fr.hb.test\n");
        let mut want = vec![
            id.clone(),
            launcher.clone(),
            put("bin/HandBrakeCLI", "x"),
            put("share/metainfo/fr.hb.metainfo.xml", "x"),
            put("share/icons/hicolor/scalable/apps/fr.hb.test.svg", "x"),
            put("share/locale/de/LC_MESSAGES/ghb.mo", "x"),
        ];
        put("bin/node", "x");
        put("share/locale/de/LC_MESSAGES/other.mo", "x");
        let other = put("bin/handbrake-other", "x");
        let old = put("bin/handbrake-old", "x");
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(long_ago).unwrap();
        // A folder with a matching name is never deleted.
        std::fs::create_dir_all(root.join("bin/handbrake-data")).unwrap();

        let pkg = Package {
            id,
            name: "HandBrake".into(),
            version: String::new(),
            source: Source::Manual,
            summary: String::new(),
            size_bytes: None,
            kind: Kind::App,
            protected: false,
            extra: launcher,
            new_version: None,
            telemetry: None,
            installed_at: None,
        };
        let mut got = files_under(&pkg, &root.to_string_lossy(), &[canonical(&other)]);
        got.sort();
        want.sort();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn only_an_apps_own_folder() {
        let root = std::env::temp_dir().join(format!("pkgtrack-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Ferrix/.git")).unwrap();
        let of = |p: &str, name: &str, others: &[String]| folder_of(&root.join(p).to_string_lossy(), name, &root, others);
        assert_eq!(of("apps/Telegram/Telegram", "Telegram", &[]), Ok(root.join("apps/Telegram")));
        assert_eq!(of("Qt/Tools/QtCreator/bin/qtcreator", "Qt Creator", &[]), Ok(root.join("Qt/Tools/QtCreator")));
        // Never the home folder, a shared folder, or one not named after the app.
        assert!(of("tool", "Tool", &[]).is_err());
        assert!(of("bin/tool", "Tool", &[]).is_err());
        assert!(of("Downloads/downloads", "Downloads", &[]).is_err());
        assert!(of("stuff/Telegram", "Telegram", &[]).is_err());
        // Never a source project, or a folder another app runs from.
        assert!(of("Ferrix/ferrix", "Ferrix", &[]).is_err());
        let other = root.join("apps/Telegram/other").to_string_lossy().into_owned();
        assert!(of("apps/Telegram/Telegram", "Telegram", &[other]).is_err());
        // Never outside the home folder.
        assert!(folder_of("/usr/bin/vmware", "vmware", &root, &[]).is_err());
        assert!(folder_of("/opt/ferrix/ferrix", "ferrix", &root, &[]).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn system_bin_only() {
        assert!(in_system_bin("/usr/local/bin/ghb", LOCAL));
        assert!(!in_system_bin("/usr/local/aws-cli/v2/aws", LOCAL));
        assert!(!in_system_bin("/usr/bin/ls", LOCAL));
        assert!(!in_system_bin("/opt/foo/bin/foo", LOCAL));
    }

    #[test]
    fn programs() {
        let f = |exec: &str| {
            let mut m = BTreeMap::new();
            m.insert("Exec".to_string(), exec.to_string());
            program_of(&m)
        };
        assert_eq!(f("/bin/ls %U").as_deref(), Some("/bin/ls"));
        assert_eq!(f("env FOO=1 \"/bin/ls\"").as_deref(), Some("/bin/ls"));
        assert_eq!(f("flatpak run org.gimp.GIMP"), None);
        assert_eq!(f("sh -c 'echo hi'"), None);
        assert_eq!(f("/nonexistent/app"), None);
        assert!(managed_elsewhere("/snap/code/12/usr/bin/code"));
        assert!(!managed_elsewhere("/opt/foo/foo"));
    }
}
