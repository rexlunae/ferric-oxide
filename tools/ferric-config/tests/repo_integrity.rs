//! Repository-wide integrity checks verifying the post-purge COSMIC desktop
//! configuration, complete recipe dependency closure, absence of legacy GUIs,
//! obsolete build options, and valid book documentation links.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn collect_files(dir: &Path, predicate: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_symlink() {
            continue;
        }
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // Skip fetched recipe build caches and git directories.
            if matches!(name, "source" | "target" | ".git") {
                continue;
            }
            collect_files(&path, predicate, out);
        } else if predicate(&path) {
            out.push(path);
        }
    }
}

fn discover_recipes(root: &Path) -> BTreeMap<String, PathBuf> {
    let mut files = Vec::new();
    collect_files(
        &root.join("recipes"),
        &|p| p.file_name().and_then(|n| n.to_str()) == Some("recipe.toml"),
        &mut files,
    );
    let mut recipes = BTreeMap::new();
    for recipe_toml in files {
        let dir = recipe_toml.parent().unwrap().to_path_buf();
        let name = dir.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            recipes.insert(name.clone(), dir.clone()).is_none(),
            "duplicate recipe name {name} at {}",
            dir.display()
        );
    }
    recipes
}

fn normalize_dep_name(raw: &str) -> &str {
    let without_prefix = raw.split_once(':').map_or(raw, |(_, rhs)| rhs);
    without_prefix
        .split_once('.')
        .map_or(without_prefix, |(lhs, _)| lhs)
}

#[test]
fn every_recipe_parses_and_has_complete_dependency_closure() {
    let root = repo_root();
    assert!(
        !root.join("recipes/wip").exists(),
        "recipes/wip should stay purged"
    );

    let recipes = discover_recipes(&root);
    assert!(
        !recipes.is_empty(),
        "repository must contain buildable recipes"
    );

    for (name, dir) in &recipes {
        let path = dir.join("recipe.toml");
        let text = fs::read_to_string(&path).unwrap();
        let value: toml::Value = toml::from_str(&text)
            .unwrap_or_else(|err| panic!("invalid TOML in {}: {err}", path.display()));

        if let Some(same_as) = value
            .get("source")
            .and_then(|s| s.get("same_as"))
            .and_then(toml::Value::as_str)
        {
            let target = dir.join(same_as).join("recipe.toml");
            assert!(
                target.is_file(),
                "recipe {name} has broken source.same_as = {same_as:?} (expected {})",
                target.display()
            );
        }

        let dep_lists = [
            value.get("build").and_then(|b| b.get("dependencies")),
            value.get("build").and_then(|b| b.get("dev-dependencies")),
            value.get("package").and_then(|p| p.get("dependencies")),
        ];
        for list in dep_lists.into_iter().flatten() {
            for dep in list.as_array().unwrap() {
                let dep_name = normalize_dep_name(dep.as_str().unwrap());
                assert!(
                    recipes.contains_key(dep_name),
                    "recipe {name} ({}) depends on missing recipe {dep_name:?}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn every_image_config_resolves_and_every_package_has_a_recipe() {
    let root = repo_root();
    let recipes = discover_recipes(&root);

    let mut config_files = Vec::new();
    collect_files(
        &root.join("config"),
        &|p| p.extension().and_then(|e| e.to_str()) == Some("toml"),
        &mut config_files,
    );
    assert!(!config_files.is_empty());

    for cfg_path in &config_files {
        let resolved = redox_installer::Config::from_file(cfg_path)
            .unwrap_or_else(|err| panic!("failed to resolve {}: {err}", cfg_path.display()));
        for (pkg, rule) in &resolved.packages {
            if matches!(rule, redox_installer::PackageConfig::Build(r) if r == "ignore") {
                continue;
            }
            let base_pkg = normalize_dep_name(pkg);
            assert!(
                recipes.contains_key(base_pkg),
                "config {} references missing recipe {pkg:?} (base {base_pkg:?})",
                cfg_path.display()
            );
        }
    }

    // Every image.config choice in features.toml must exist in config/.
    let features: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("features.toml")).unwrap()).unwrap();
    let image_opt = features["option"]
        .as_array()
        .unwrap()
        .iter()
        .find(|opt| opt.get("id").and_then(toml::Value::as_str) == Some("image.config"))
        .expect("features.toml must define image.config");
    for choice in image_opt["choices"].as_array().unwrap() {
        let name = choice["value"].as_str().unwrap();
        let path = root.join("config").join(format!("{name}.toml"));
        assert!(
            path.is_file(),
            "features.toml image.config choice {name:?} has no config file at {}",
            path.display()
        );
    }
}

#[test]
fn cosmic_desktop_is_default_and_orbital_and_other_guis_are_gone() {
    let root = repo_root();
    let recipes = discover_recipes(&root);

    let desktop = redox_installer::Config::from_file(&root.join("config/desktop.toml")).unwrap();
    for required in [
        "cosmic-comp",
        "cosmic-panel",
        "cosmic-app-library",
        "cosmic-settings",
        "cosmic-term",
        "cosmic-files",
        "cosmic-edit",
        "cosmic-icons",
        "cosmic-wallpapers",
        "libcosmic-wayland",
        "libwayland",
        "wayland-protocols",
        "seatd",
        "libxkbcommon",
        "xkeyboard-config",
        "libdrm",
        "mesa",
        "fox",
    ] {
        assert!(
            desktop.packages.contains_key(required),
            "config/desktop.toml must ship {required}"
        );
    }

    let file_data = |target: &str| -> String {
        desktop
            .files
            .iter()
            .rev()
            .find(|f| f.path == target)
            .unwrap_or_else(|| panic!("config/desktop.toml missing {target}"))
            .data
            .clone()
    };

    let init_unit = file_data("/usr/lib/init.d/20_cosmic");
    assert!(init_unit.contains("cosmic-session"), "{init_unit}");
    assert!(!init_unit.contains("orbital"), "{init_unit}");
    assert!(!init_unit.contains("netsurf"), "{init_unit}");

    let session = file_data("/usr/bin/cosmic-session");
    assert!(session.contains("cosmic-comp wayland-session"), "{session}");
    assert!(!session.contains("COSMIC_BACKEND=winit"), "{session}");
    assert!(!session.contains("orbital"), "{session}");
    assert!(session.contains("COSMIC_DEBUG"), "{session}");

    let wayland_session = file_data("/usr/bin/wayland-session");
    assert!(
        wayland_session.contains("cosmic-panel"),
        "{wayland_session}"
    );
    assert!(
        wayland_session.contains("libcosmic-wayland_application"),
        "{wayland_session}"
    );

    // COSMIC recipes that pull gettext-sys via libcosmic/freedesktop-desktop-entry
    // must use the prebuilt Redox gettext sysroot instead of compiling bundled gnulib.
    for gettext_recipe in [
        "recipes/cosmic/cosmic-panel/recipe.toml",
        "recipes/cosmic/cosmic-app-library/recipe.toml",
        "recipes/cosmic/cosmic-applets/recipe.toml",
        "recipes/cosmic/cosmic-osd/recipe.toml",
        "recipes/cosmic/libcosmic-wayland/recipe.toml",
    ] {
        let recipe = fs::read_to_string(root.join(gettext_recipe)).unwrap();
        assert!(
            recipe.contains("\"gettext\"") && recipe.contains("GETTEXT_DIR"),
            "{gettext_recipe} must depend on gettext and export GETTEXT_DIR"
        );
    }

    // Ensure no orbital init unit or login scheme remains.
    assert!(
        !desktop.files.iter().any(|f| f.path.contains("orbital")),
        "desktop config must not install orbital init files"
    );
    let login_schemes = file_data("/etc/login_schemes.toml");
    assert!(!login_schemes.contains("\"orbital\""), "{login_schemes}");

    // Forbidden legacy GUI, desktop, and package-manager recipes.
    for forbidden in [
        "orbital",
        "liborbital",
        "orbdata",
        "orbterm",
        "orbutils",
        "installer-gui",
        "netsurf",
        "pkgutils",
        "xserver-xorg",
        "xfce4-full",
        "mate-common",
        "gnome-shell",
        "plasma-desktop",
        "acid",
        "os-test",
    ] {
        assert!(
            !recipes.contains_key(forbidden),
            "forbidden legacy recipe {forbidden} must not exist"
        );
    }

    // Mesa and libxkbcommon must stay free of liborbital and X11.
    let mesa = fs::read_to_string(root.join("recipes/libs/mesa/recipe.toml")).unwrap();
    assert!(!mesa.contains("\"liborbital\""), "{mesa}");
    assert!(!mesa.contains("-lorbital"), "{mesa}");
    assert!(!mesa.contains("-Dplatforms=redox"), "{mesa}");

    let xkb = fs::read_to_string(root.join("recipes/libs/libxkbcommon/recipe.toml")).unwrap();
    assert!(xkb.contains("-Denable-x11=false"), "{xkb}");
    assert!(!xkb.contains("libxcb"), "{xkb}");
}

#[test]
fn obsolete_build_options_drivers_and_tooling_stay_removed() {
    let root = repo_root();

    // Obsolete top-level/build tooling must stay deleted.
    for absent in [
        "podman",
        "podman_bootstrap.sh",
        "mk/podman.mk",
        "mk/virtualbox.mk",
        "mk/ci.mk",
        "flake.nix",
        "flake.lock",
        "redox.ipxe",
        "build.sh",
        "config/x11.toml",
        "config/wayland.toml",
        "config/desktop-minimal.toml",
        "config/desktop-contain.toml",
        "config/acid.toml",
        "config/os-test.toml",
        "config/tests.toml",
        "userspace/base/drivers/vboxd",
        "userspace/base/drivers/audio/sb16d",
        "userspace/base/drivers/storage/bcm2835-sdhcid",
        "userspace/base/drivers/storage/ided",
        "userspace/base/drivers/net/rtl8139d",
        "userspace/base/init.initfs.d/40_bcm2835-sdhcid.service",
    ] {
        assert!(
            !root.join(absent).exists(),
            "obsolete path {absent} must remain removed"
        );
    }

    // features.toml must not reintroduce removed obsolete options.
    let features: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("features.toml")).unwrap()).unwrap();
    let option_ids: BTreeSet<&str> = features["option"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o.get("id").and_then(toml::Value::as_str))
        .collect();
    for removed_opt in ["build.podman", "packages.manager", "kernel.pti"] {
        assert!(
            !option_ids.contains(removed_opt),
            "obsolete features.toml option {removed_opt} must remain removed"
        );
    }

    let cpu_opt = features["option"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o.get("id").and_then(toml::Value::as_str) == Some("cpu.x86_64_level"))
        .unwrap();
    let levels: Vec<&str> = cpu_opt["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["value"].as_str().unwrap())
        .collect();
    assert_eq!(levels, ["v3", "v4"]);

    // userspace/base Cargo.toml and Makefile must not reference removed legacy drivers.
    let base_cargo = fs::read_to_string(root.join("userspace/base/Cargo.toml")).unwrap();
    let base_mk = fs::read_to_string(root.join("userspace/base/Makefile")).unwrap();
    for driver in ["vboxd", "sb16d", "bcm2835-sdhcid", "ided", "rtl8139d"] {
        assert!(
            !base_cargo.contains(driver),
            "userspace/base/Cargo.toml mentions {driver}"
        );
        assert!(
            !base_mk.contains(driver),
            "userspace/base/Makefile mentions {driver}"
        );
    }
}

#[test]
fn book_summary_and_internal_links_are_valid() {
    let root = repo_root();
    let docs_dir = root.join("docs/src");
    let mut md_files = Vec::new();
    collect_files(
        &docs_dir,
        &|p| p.extension().and_then(|e| e.to_str()) == Some("md"),
        &mut md_files,
    );
    assert!(!md_files.is_empty());

    for path in md_files {
        let content = fs::read_to_string(&path).unwrap();
        let mut in_fence = false;
        for line in content.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            let mut rest = line;
            while let Some(open) = rest.find("](") {
                rest = &rest[open + 2..];
                let Some(close) = rest.find(')') else {
                    break;
                };
                let raw_href = rest[..close].trim();
                rest = &rest[close + 1..];
                let href = raw_href.split_whitespace().next().unwrap_or("");
                if href.is_empty()
                    || href.starts_with("http://")
                    || href.starts_with("https://")
                    || href.starts_with("mailto:")
                    || href.starts_with('#')
                {
                    continue;
                }
                let target = href.split('#').next().unwrap_or("");
                if target.is_empty() {
                    continue;
                }
                let resolved = path.parent().unwrap().join(target);
                assert!(
                    resolved.exists(),
                    "broken doc link in {}: ({raw_href}) -> {}",
                    path.display(),
                    resolved.display()
                );
            }
        }
    }
}
