use ferric_fspath::{ROOT_INO, normalize, path_ino};
use veritest::property;

fn build_path(segs: &[String], absolute: bool) -> String {
    let mut parts = Vec::with_capacity(segs.len());
    for (idx, seg) in segs.iter().enumerate() {
        match idx % 5 {
            0 if seg.is_empty() => parts.push("."),
            1 => parts.push(".."),
            2 => parts.push(""),
            _ => parts.push(seg.as_str()),
        }
    }
    if absolute {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

#[property(cases = 256, seed = 0xfe01_0001)]
fn normalize_is_canonical_and_idempotent(
    start_segs: Vec<String>,
    rel_segs: Vec<String>,
    is_abs: bool,
) {
    let start = build_path(&start_segs, true);
    let path = build_path(&rel_segs, is_abs);
    let normalized = normalize(&start, &path);

    assert!(normalized.starts_with('/'));
    assert!(!normalized.contains("//"));
    if normalized != "/" {
        assert!(!normalized.ends_with('/'));
        for part in normalized[1..].split('/') {
            assert!(!part.is_empty());
            assert_ne!(part, ".");
            assert_ne!(part, "..");
        }
    }

    assert_eq!(normalize("/", &normalized), normalized);
    if is_abs {
        assert_eq!(normalized, normalize("/unrelated/prefix", &path));
    }
}

#[property(cases = 256, seed = 0xfe01_0002)]
fn path_ino_is_deterministic_and_non_reserved(path: String) {
    assert_eq!(path_ino("/"), ROOT_INO);
    let ino = path_ino(&path);
    assert_eq!(ino, path_ino(&path));
    if path != "/" {
        assert!(ino >= (1u64 << 63));
    }
}

fn sanitize_segment(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw.chars().filter(|&c| c != '/').collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned
    }
}

#[property(cases = 256, seed = 0xfe01_0003)]
fn normalize_resolves_parent_segments(raw_a: String, raw_b: String, raw_c: String) {
    let a = sanitize_segment(&raw_a, "alpha");
    let b = sanitize_segment(&raw_b, "beta");
    let c = sanitize_segment(&raw_c, "gamma");

    assert_eq!(
        normalize(&format!("/{a}/{b}"), &format!("../{c}")),
        format!("/{a}/{c}")
    );
    assert_eq!(normalize(&format!("/{a}"), ".."), "/");
    assert_eq!(normalize("/", ".."), "/");
    assert_eq!(normalize(&format!("/{a}/{b}"), "../.."), "/");
}
