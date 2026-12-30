//! The committed code must be what `protocol/proto` generates.

use std::fs;
use std::path::{Path, PathBuf};

use prost_reflect::{DescriptorPool, Kind};

fn proto_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol/proto")
}

fn proto_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            proto_files(&path, found);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "proto")
        {
            found.push(path);
        }
    }
    found.sort();
}

fn descriptors() -> prost_reflect::prost_types::FileDescriptorSet {
    let mut files = Vec::new();
    proto_files(&proto_root(), &mut files);
    assert!(!files.is_empty(), "no .proto files found");
    protox::compile(files, [proto_root()]).unwrap()
}

#[test]
fn generated_code_is_up_to_date() {
    let fresh = Path::new(env!("CARGO_TARGET_TMPDIR")).join("generated");
    let _ = fs::remove_dir_all(&fresh);
    fs::create_dir_all(&fresh).unwrap();
    prost_build::Config::new()
        .out_dir(&fresh)
        .include_file("mod.rs")
        // The deployment carries an envelope, a view and the reasons for a pause.
        .boxed(".sigla.keeper.status.v1.StatusChange.change.deployment")
        // Keep CommandRejected small when there is no earlier end receipt.
        .boxed(".sigla.keeper.command.v1.EarlierResult.end")
        // Hold a secret; src/lib.rs implements `Debug` without it.
        .skip_debug([
            ".sigla.keeper.local.v1.InviteOpened",
            ".sigla.keeper.pairing.v1.PairingInvite",
            ".sigla.keeper.relay.v1.TicketIssued",
        ])
        .compile_fds(descriptors())
        .unwrap();

    let committed = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/generated");
    if std::env::var_os("UPDATE_GENERATED").is_some() {
        let _ = fs::remove_dir_all(&committed);
        fs::create_dir_all(&committed).unwrap();
        for (name, content) in read_dir(&fresh) {
            fs::write(committed.join(name), content).unwrap();
        }
        return;
    }
    assert!(
        read_dir(&fresh) == read_dir(&committed),
        "src/generated does not match protocol/proto; run: \
         UPDATE_GENERATED=1 cargo test -p keeper-protocol --test generated"
    );
}

fn read_dir(dir: &Path) -> Vec<(String, String)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            (name, fs::read_to_string(path).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// A message that no other message contains either travels on its own or is
/// signed as bytes. Both need a version.
#[test]
fn standalone_messages_start_with_a_version() {
    let pool = DescriptorPool::from_file_descriptor_set(descriptors()).unwrap();
    let mut contained = Vec::new();
    for message in pool.all_messages() {
        for field in message.fields() {
            if let Kind::Message(inner) = field.kind() {
                contained.push(inner.full_name().to_owned());
            }
        }
    }
    let mut standalone = 0;
    for message in pool.all_messages() {
        let name = message.full_name();
        if !name.starts_with("sigla.") || contained.iter().any(|inner| inner == name) {
            continue;
        }
        standalone += 1;
        let versioned = message.get_field(1).is_some_and(|field| {
            field.name() == "protocol_version" && field.kind() == Kind::Uint32
        });
        assert!(
            versioned,
            "{name} must start with uint32 protocol_version = 1"
        );
    }
    assert!(standalone > 0, "no messages checked");
}
