//! Checks on `scripts/worker/`, which run on a rented server and cannot be tested there from CI.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const PINNED_REV: &str = "3237c1496bb7566637d2bacf51c67d8c984d4e56";

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &str) -> String {
    fs::read_to_string(repo().join(path)).unwrap()
}

fn worker_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(repo().join("scripts/worker"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
}

/// The `content: |` block that cloud-init writes to `path`, without its indentation.
fn embedded(yaml: &str, path: &str) -> String {
    let start = yaml
        .find(&format!("  - path: {path}\n"))
        .unwrap_or_else(|| panic!("{path} is not written"));
    let rest = &yaml[start..];
    let body = &rest[rest.find("content: |\n").unwrap() + "content: |\n".len()..];
    let mut out = String::new();
    for line in body.split_inclusive('\n') {
        if line == "\n" {
            out.push('\n');
        } else if let Some(text) = line.strip_prefix("      ") {
            out.push_str(text);
        } else {
            break;
        }
    }
    // A block ends at the first line indented less; blank lines before it are not part of it.
    while out.ends_with("\n\n") {
        out.pop();
    }
    out
}

#[test]
fn cloud_init_embeds_the_bootstrap_script_byte_for_byte() {
    let yaml = read("scripts/worker/hetzner-cloud-init.yaml");
    let script = read("scripts/worker/bootstrap-rattle.sh");
    assert!(yaml.starts_with("#cloud-config\n"));
    assert!(
        embedded(&yaml, "/usr/local/bin/bootstrap-rattle.sh") == script,
        "copy scripts/worker/bootstrap-rattle.sh into hetzner-cloud-init.yaml, indented by six spaces"
    );
    assert!(yaml.contains("- [/usr/local/bin/bootstrap-rattle.sh, system]"));
    assert!(yaml.contains("      - <SSH_PUBLIC_KEY>\n"));
}

#[test]
fn every_pin_names_the_same_rattle_revision() {
    let yaml = read("scripts/worker/hetzner-cloud-init.yaml");
    let env = embedded(&yaml, "/etc/rattle-worker.env");
    assert!(env.contains(&format!("RATTLE_REV={PINNED_REV}\n")), "{env}");
    let script = read("scripts/worker/bootstrap-rattle.sh");
    assert!(script.contains(&format!("RATTLE_REV=${{RATTLE_REV:-{PINNED_REV}}}\n")));
    // The root module repeats Rattle's toolchain pin at this revision.
    assert!(read("templates/MODULE.bazel.tmpl").contains(PINNED_REV));
}

#[test]
fn bootstrap_checks_the_cpu_features_doctor_checks() {
    let doctor = read("src/doctor.rs");
    let line = doctor
        .lines()
        .find(|line| line.starts_with("const CPU_FLAGS: &str = "))
        .unwrap();
    let flags = line.split('"').nth(1).unwrap();
    let script = read("scripts/worker/bootstrap-rattle.sh");
    assert!(
        script.contains(&format!("CPU_FLAGS=\"{flags}\"\n")),
        "{flags}"
    );
}

#[test]
fn worker_scripts_parse() {
    for path in worker_files() {
        let name = path.file_name().unwrap().to_str().unwrap();
        if !name.ends_with(".sh") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let shells: &[&str] = if text.starts_with("#!/bin/sh\n") {
            &["sh", "bash"]
        } else {
            assert!(text.starts_with("#!/bin/bash\n"), "{name}");
            &["bash"]
        };
        for shell in shells {
            let status = Command::new(shell).arg("-n").arg(&path).status().unwrap();
            assert!(status.success(), "{shell} -n {name}");
        }
    }
}

#[test]
fn worker_files_carry_no_personal_data() {
    for path in worker_files() {
        let text = fs::read_to_string(&path).unwrap();
        let name = Path::new(&path).display();
        for key in ["ssh-ed25519 AAAA", "ssh-rsa AAAA", "ecdsa-sha2"] {
            assert!(!text.contains(key), "{name} holds a public key");
        }
        for word in text.split(|c: char| c.is_whitespace() || "\"'(),;<>[]{}=".contains(c)) {
            let parts: Vec<&str> = word.split('.').collect();
            let address = parts.len() == 4
                && parts
                    .iter()
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
            assert!(!address, "{name} names the address {word}");
            if let Some((user, domain)) = word.split_once('@') {
                assert!(
                    user.is_empty() || !domain.contains('.') || domain.starts_with('$'),
                    "{name} holds the address {word}"
                );
            }
        }
    }
}
