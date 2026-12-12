use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

fn readers() -> (Vec<DeviceIdentity>, Manifest, TrustPin, OwnerKey) {
    let identities = vec![generate_device_identity(), generate_device_identity()];
    let owner = OwnerKey::from_secret_bytes(&[7; 32]).unwrap();
    let manifest = Manifest {
        version: VERSION,
        tenant_id: "personal".into(),
        key_epoch: 2,
        expires_unix_secs: 9_007_199_254_740_991,
        readers: identities
            .iter()
            .enumerate()
            .map(|(i, identity)| Recipient {
                device_id: format!("device-{i}"),
                key_id: format!("reader-{i}"),
                recipient: identity.to_public().to_string(),
            })
            .collect(),
    };
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 2,
        manifest_digest: manifest_digest(&manifest).unwrap(),
    };
    (identities, manifest, pin, owner)
}

fn context() -> RawContext {
    RawContext {
        tenant_id: "personal".into(),
        device_id: "capture-linux".into(),
        key_epoch: 2,
        raw_ref: new_raw_ref(),
        session_id: "session-1".into(),
        harness: "codex".into(),
        event: "UserPromptSubmit".into(),
    }
}
fn payload_fields() -> (BTreeMap<String, String>, BTreeMap<String, Vec<String>>) {
    (
        BTreeMap::from([("gently.prompt".into(), "private fixture content".into())]),
        BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
    )
}
fn object() -> (RawObject, Vec<DeviceIdentity>, VerifiedManifest) {
    let (ids, manifest, pin, owner) = readers();
    let verified =
        VerifiedManifest::verify(&sign_manifest(manifest, &owner).unwrap(), &pin).unwrap();
    let (fields, bindings) = payload_fields();
    let object = seal(&verified, context(), fields, bindings).unwrap();
    (object, ids, verified)
}

#[test]
fn owner_signed_manifest_enrolls_public_readers() {
    let (_, manifest, pin, owner) = readers();
    let signed = sign_manifest(manifest.clone(), &owner).unwrap();
    assert_eq!(
        VerifiedManifest::verify(&signed, &pin).unwrap().manifest(),
        &manifest
    );
}

#[test]
fn signed_manifest_rejects_recipient_substitution_wrong_owner_tenant_and_rollback() {
    let (_, manifest, pin, owner) = readers();
    let signed = sign_manifest(manifest, &owner).unwrap();
    let mut altered = signed.clone();
    altered.manifest.readers[0].recipient = generate_device_identity().to_public().to_string();
    assert!(VerifiedManifest::verify(&altered, &pin).is_err());
    let wrong_owner = TrustPin {
        owner_verify_key_b64: OwnerKey::generate().verification_key_b64(),
        ..pin.clone()
    };
    assert!(VerifiedManifest::verify(&signed, &wrong_owner).is_err());
    let wrong_tenant = TrustPin {
        tenant_id: "another".into(),
        ..pin.clone()
    };
    assert!(VerifiedManifest::verify(&signed, &wrong_tenant).is_err());
    let rollback = TrustPin {
        min_epoch: 3,
        ..pin
    };
    assert!(VerifiedManifest::verify(&signed, &rollback).is_err());
}

#[test]
fn manifest_rejects_empty_duplicate_and_unsupported_readers() {
    let (_, manifest, _, owner) = readers();
    let mut candidate = manifest;
    candidate.readers.push(candidate.readers[0].clone());
    assert!(sign_manifest(candidate, &owner).is_err());
    let (_, mut manifest, _, owner) = readers();
    manifest.readers.clear();
    assert!(sign_manifest(manifest, &owner).is_err());
    let (_, mut manifest, _, owner) = readers();
    manifest.readers[0].recipient = "age1se1untrustedpluginrecipient".into();
    assert!(sign_manifest(manifest, &owner).is_err());
}

#[test]
fn manifest_expiry_requires_recent_local_policy_refresh() {
    let (_, mut manifest, mut pin, owner) = readers();
    manifest.expires_unix_secs = 100;
    pin.manifest_digest = manifest_digest(&manifest).unwrap();
    let signed = sign_manifest(manifest, &owner).unwrap();
    assert!(VerifiedManifest::verify_at(&signed, &pin, 99).is_ok());
    assert!(VerifiedManifest::verify_at(&signed, &pin, 100).is_err());
    assert!(VerifiedManifest::verify_at(&signed, &pin, 101).is_err());
}

#[test]
fn plain_reader_identity_for_a_vault_loads_natively_and_matches_its_recipient() {
    use age::secrecy::ExposeSecret;
    let (recipient, secret) = generate_identity();
    assert!(recipient.starts_with("age1pq1"));
    assert!(secret.expose_secret().starts_with("AGE-SECRET-KEY-PQ-"));
    // Exactly what a provider injects and the launcher pipes to the exporter.
    let identities =
        load_identities_from_reader(format!("{}\n", secret.expose_secret()).as_bytes()).unwrap();
    let ciphertext = encrypt_bytes(&[recipient], b"synthetic content").unwrap();
    assert_eq!(
        &**decrypt_bytes(&ciphertext, &identities, 100).unwrap(),
        b"synthetic content"
    );
}

#[test]
fn software_reader_identity_is_created_encrypted_and_unlocks_explicitly() {
    let (recipient, encrypted) =
        generate_encrypted_identity("synthetic test passphrase only").unwrap();
    assert!(encrypted.starts_with(b"age-encryption.org/v1\n"));
    assert!(!String::from_utf8_lossy(&encrypted).contains("AGE-SECRET-KEY-"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reader.identity.age");
    std::fs::write(&path, encrypted).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        &path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .unwrap();
    assert!(load_identities_with_passphrase(&path, "wrong synthetic passphrase").is_err());
    let identities =
        load_identities_with_passphrase(&path, "synthetic test passphrase only").unwrap();
    let ciphertext = encrypt_bytes(&[recipient], b"synthetic content").unwrap();
    assert_eq!(
        &**decrypt_bytes(&ciphertext, &identities, 100).unwrap(),
        b"synthetic content"
    );
}

#[test]
fn native_public_only_capture_can_be_opened_by_either_enrolled_reader() {
    let (object, ids, _) = object();
    object.validate().unwrap();
    let encoded = serde_json::to_string(&object).unwrap();
    assert!(!encoded.contains("private fixture content"));
    for id in ids {
        let identities = ReaderIdentities::from_native(vec![id]);
        let payload = open(&object, &object.context, &identities).unwrap();
        assert_eq!(payload.fields["gently.prompt"], "private fixture content");
        assert_eq!(payload.bindings["gently.prompt"], ["0123456789abcdef"]);
    }
}

#[test]
fn raw_refs_and_equal_content_ciphertexts_are_random() {
    let (object, _, manifest) = object();
    let (fields, bindings) = payload_fields();
    let second = seal(&manifest, object.context.clone(), fields, bindings).unwrap();
    assert_ne!(second.ciphertext_b64, object.ciphertext_b64);
    let reference = new_raw_ref();
    assert_eq!(reference.len(), 32);
    assert!(reference
        .bytes()
        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_ne!(reference, new_raw_ref());
}

#[test]
fn decrypt_rejects_wrong_reader_tampered_ciphertext_and_swapped_context() {
    let (object, ids, _) = object();
    let identities = ReaderIdentities::from_native(vec![ids.into_iter().next().unwrap()]);
    let stranger = ReaderIdentities::from_native(vec![generate_device_identity()]);
    assert!(open(&object, &object.context, &stranger).is_err());
    let mut tampered = object.clone();
    let mut bytes = STANDARD.decode(&tampered.ciphertext_b64).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    tampered.ciphertext_b64 = STANDARD.encode(bytes);
    assert!(open(&tampered, &tampered.context, &identities).is_err());
    let mut swapped = object.clone();
    swapped.context.session_id = "other-session".into();
    assert!(open(&swapped, &swapped.context, &identities).is_err());
    let mut different_field_context = object.context.clone();
    different_field_context.raw_ref = new_raw_ref();
    assert!(open(&object, &different_field_context, &identities).is_err());
}

#[test]
fn object_rejects_plaintext_malformed_data_unknown_fields_and_excess_size() {
    let (mut object, _, _) = object();
    object.ciphertext_b64 = STANDARD.encode(b"private fixture content");
    assert!(object.validate().is_err());
    object.ciphertext_b64 = "invalid base64".into();
    assert!(object.validate().is_err());
    object.ciphertext_b64 = STANDARD.encode(vec![0; MAX_CIPHERTEXT_BYTES + 1]);
    assert!(object.validate().is_err());
    let mut json = serde_json::to_value(&object).unwrap();
    json["plaintext"] = serde_json::Value::String("fixture".into());
    assert!(serde_json::from_value::<RawObject>(json).is_err());
}

#[test]
fn ciphertext_decrypt_limit_and_field_bindings_are_enforced() {
    let (object, ids, manifest) = object();
    let identities = ReaderIdentities::from_native(vec![ids.into_iter().next().unwrap()]);
    assert!(matches!(
        decrypt_bytes(&object.ciphertext_b64, &identities, 1),
        Err(Error::Oversized("decrypted data"))
    ));
    let (fields, mut bindings) = payload_fields();
    bindings.insert("gently.assistant".into(), vec!["span".into()]);
    assert!(seal(&manifest, context(), fields, bindings).is_err());
    let fields = BTreeMap::from([("gently.prompt".into(), "x".repeat(MAX_PLAINTEXT_BYTES + 1))]);
    let bindings = BTreeMap::from([("gently.prompt".into(), vec!["span".into()])]);
    assert!(matches!(
        seal(&manifest, context(), fields, bindings),
        Err(Error::Oversized("plaintext"))
    ));
    assert_eq!(
        Error::Oversized("plaintext").to_string(),
        "invalid raw encryption data: plaintext exceeds size limit"
    );
}

#[test]
fn owner_key_round_trips_only_inside_age_ciphertext() {
    let id = generate_device_identity();
    let identities = ReaderIdentities::from_native(vec![id.clone()]);
    let key = OwnerKey::generate();
    let encrypted = encrypt_bytes(&[id.to_public().to_string()], &key.secret_bytes()).unwrap();
    let decrypted = decrypt_bytes(&encrypted, &identities, 32).unwrap();
    let restored = OwnerKey::from_secret_bytes(&decrypted).unwrap();
    assert_eq!(restored.verification_key_b64(), key.verification_key_b64());
}

#[test]
fn explicit_reader_loads_identity_file_without_capture_key_access() {
    use age::secrecy::ExposeSecret;
    let dir = tempfile::tempdir().unwrap();
    let id = generate_device_identity();
    let path = dir.path().join("synthetic-reader.agekey");
    std::fs::write(&path, id.to_string().expose_secret()).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        &path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .unwrap();
    let identities = load_identities(&path).unwrap();
    let encrypted = encrypt_bytes(&[id.to_public().to_string()], b"fixture").unwrap();
    assert_eq!(
        &**decrypt_bytes(&encrypted, &identities, 100).unwrap(),
        b"fixture"
    );
}

#[test]
fn mac_hardware_tag_recipient_encrypts_natively_without_plugin_access() {
    // Public recipient from age's native tag interoperability fixture. No
    // identity, plugin executable or hardware interaction is used in capture.
    let recipient = "age1tag1qt8lw0ual6avlwmwatk888yqnmdamm7xfd0wak53ut6elz5c4swx2yqdj4e";
    let cipher = encrypt_bytes(&[recipient.into()], b"public-only fixture").unwrap();
    let object = RawObject {
        version: VERSION,
        context: context(),
        ciphertext_b64: cipher,
    };
    object.validate().unwrap();
}

#[test]
fn encrypted_armored_identity_unlocks_with_explicit_reader_callback() {
    let (recipient, encrypted) =
        generate_encrypted_identity("synthetic armor test passphrase").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reader.identity.age.asc");
    let mut armored =
        age::armor::ArmoredWriter::wrap_output(Vec::new(), age::armor::Format::AsciiArmor).unwrap();
    use std::io::Write;
    armored.write_all(&encrypted).unwrap();
    let armored = armored.finish().unwrap();
    std::fs::write(&path, armored).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        &path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .unwrap();
    let identities =
        load_identities_with_passphrase(&path, "synthetic armor test passphrase").unwrap();
    let ciphertext = encrypt_bytes(&[recipient], b"fixture").unwrap();
    assert_eq!(
        &**decrypt_bytes(&ciphertext, &identities, 100).unwrap(),
        b"fixture"
    );
}

#[test]
fn tenant_device_key_ids_and_epochs_match_cloud_transport_bounds() {
    let (_, manifest, _, owner) = readers();
    for id in ["with.dot".to_owned(), "x".repeat(65), "../escape".into()] {
        let mut candidate = manifest.clone();
        candidate.tenant_id = id.clone();
        assert!(sign_manifest(candidate, &owner).is_err());
        let mut candidate = manifest.clone();
        candidate.readers[0].key_id = id;
        assert!(sign_manifest(candidate, &owner).is_err());
    }
    let mut too_large = manifest;
    too_large.key_epoch = 9_007_199_254_740_992;
    assert!(sign_manifest(too_large, &owner).is_err());
    let (mut object, _, _) = object();
    object.context.device_id = "unsafe.device".into();
    assert!(object.validate().is_err());
}

#[test]
fn trusted_executable_selection_rejects_repository_and_relative_paths() {
    assert!(!trusted_binary_path(Path::new("./age-plugin-se")));
    assert!(!trusted_binary_path(Path::new(
        "/tmp/repository/age-plugin-se"
    )));
    assert!(!trusted_binary_path(Path::new("/usr/bin/age")));
    assert!(trusted_binary_path(Path::new(
        "/opt/homebrew/Cellar/age-plugin-se/0.2.1/bin/age-plugin-se"
    )));
    assert!(trusted_binary_path(Path::new(
        "/opt/homebrew/bin/age-plugin-se"
    )));
}

/// Sealed fixtures plus each file key, recovered with the native reader so a
/// synthetic plugin can hand them back over the identity-v1 protocol.
/// Public `age1tagpq1...` test vector from the `age` crate (ML-KEM-768 + P-256).
const TEST_TAGPQ_RECIPIENT: &str = "age1tagpq1m3e4wvp6hzcrn9exhy0ae3xfx2sjymp594k3tg7j4dpmj922we65vtnmrt2pyallax8669zqkr2pmfchptr4n38kug2xmcmp3adk2lnjqu00x5kxz5pvhmrltvfh9wuq973pcx35cnq8syn9qd3tzpehgztl4xpzr3tpd67g8af9trnjpc05gh7wu536aq4qt2y8zhsm4tvrfpsfl36qs5fpzysnk3sp9w77qzeg49357xex40v4s2lvt620swyys7u8yxdcnu4rkkwxdmt55gsuc3h5c5swahnegjgqwc60hn085ec3sjztwm45l44y3j2at9t6v9zra4ek3kek6waecqm98yaxl37w0d2zra626nz63jdm5sg59w7lyptw83zm6fntd8d0x03a9z6h9prfgpygzar6zrxjcrt4cdctk2mhf95s4a6v4zklfd49xhpsaeujm57thx2x3e3hwzc86ftfhmq5mkxxz3d6r8ws24xj4qfn73eyezg2wy094e3why592pghz27ruq3vkyegrv80eftnw9wqzwgvnwyseaus0yt84fylzrpzp6x2fguxuqjmgudr8xd33qm30evdpxd3jvjg8qh4q60kyq80jgff369k7nrepdc38grd2dava520excqp0ey0x39khx8ry03yffcatgv84fsx5j49djpapedsy693zute5xv5g2ewzrlj5se7akvkc4g4vmzhputpq8eyj9wz5dz6qtn7g3cfpd95nahw4ytspan0feyye04dcylv24ege7zkaj004gjwcxqxfqu2quawa83sx452jqjn8t48czp0xspwgnmvjyhttzzy6nhq8xzkdwnvsfefkwva6asrqc93zjn4rly5gnlv93xy3uzmr39szvjnf63426qzyeyvguc4vdcquwgsxgq236afcpqz866ny4tn7ckc0umefj242rt5vtvwqzzrvfev2mpvqcufp9pqvefyv4ftyuhgausfzuaadsczeykmft5wv3frzgrcp9ztr93h478ke4t86spp2uhyjkj73mp9g92ddk2fpv7v3njzsqgwhq3789sqrgkskehn0zjscckhwftyq4vet7vrlx2hs5kd9cwnq6t0djffhh3zquh4j3p0yaj9z2rc9wykg0usqw7983rrgur9jg8rnnqypwcz2lyclnnc705fc5g3an93ps60q6mxqp85u0ewtxdjlqcks84yduft0a0g6e7naew3v9u2d08knarvajn8q3gq9pgxde3s7nx94lus48wwvw2xjm7k82tvylec2393jdsuvch2xpe77w8hpv9nvsxfsrs270njpmfvpmgyk2cffl9tjp3qqcc4dfkf5rme2dg0x7ew8g39www5smm705q5da4eqvnqwrkavtq6xje9ss38hnkglz4eddz8f5qruvqmq2ff9l22gwkv8h432rdkysy0grkul8e2fedvkyyapfxt760udcgu92m54wl9yavmj4ga3ph9r5n99cjrq6wj5v33x33fe5vkjvfwnnt40wuv2hyexc9f4ylyqv9ldqq9epd4yuv8vrsfx2qy2kqz08kqhnzspy6s0x8fa5c2xkg5y2q0rvz4vnk7rp0acg6eksc3t7cxnn8y7glkjsqja3p56uz6vvhcw55d3ysad0hvsqxpjnc7svenf2gc5xn5kyr0et2vvyruxlnpqcdpqh9pzplumy5yzjxftyzh9ujfw0jq7ee60zx2x23p0jzyh9dvmly8p9h9ysptlqu7kwnejd65dnr75a0np2fvke8xen38r57w6z3wz3mycjmmn267wwxndfh9jdps7uxtct2wwfgamkpa5ap8s96lhfjztpwcm6fguhphu38yunu2v4vz3syzrvgwtqpemkewzp766nyu6texxvjlaemnhyyqutkcy6a42vqfsz49rw5wr4gt70r4vdaasehqjg46fnyts4sthrxadfllha3avu49wsj2c4jx";
/// Classic `age1tag1...` test vector (P-256 only, legacy compatibility).
const TEST_CLASSIC_TAG_RECIPIENT: &str =
    "age1tag1qt8lw0ual6avlwmwatk888yqnmdamm7xfd0wak53ut6elz5c4swx2yqdj4e";

#[cfg(unix)]
fn sealed_with_file_keys(count: usize) -> (Vec<RawObject>, Vec<String>) {
    use age::secrecy::ExposeSecret;
    let (ids, mut manifest, _, owner) = readers();
    // Include a public PQ tag recipient so every sealed object contains both a
    // `mlkem768x25519` stanza and a real `mlkem768p256tagv2` SE stanza while
    // `ids[0]` still unwraps the file key cleanly in tests.
    manifest.readers.push(Recipient {
        device_id: "se-fixture".into(),
        key_id: "se-key".into(),
        recipient: TEST_TAGPQ_RECIPIENT.into(),
    });
    let pin = TrustPin {
        tenant_id: manifest.tenant_id.clone(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: manifest.key_epoch,
        manifest_digest: manifest_digest(&manifest).unwrap(),
    };
    let verified =
        VerifiedManifest::verify(&sign_manifest(manifest, &owner).unwrap(), &pin).unwrap();
    let objects: Vec<RawObject> = (0..count)
        .map(|_| {
            let (fields, bindings) = payload_fields();
            seal(&verified, context(), fields, bindings).unwrap()
        })
        .collect();
    let keys = objects
        .iter()
        .map(|object| {
            let stanzas =
                header_stanzas(&decode_ciphertext(&object.ciphertext_b64).unwrap()).unwrap();
            let key = age::Identity::unwrap_stanzas(&ids[0], &stanzas)
                .unwrap()
                .unwrap();
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(key.expose_secret())
        })
        .collect();
    (objects, keys)
}

/// A synthetic identity-v1 plugin: checks its sanitized launch, records it,
/// consumes phase 1, then runs `phase_two` (shell) and ends the session.
#[cfg(unix)]
fn synthetic_plugin(dir: &Path, phase_two: &str) -> ReaderIdentities {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("age-plugin-se");
    let launches = dir.join("launches");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ -z \"$AGEDEBUG\" ] || exit 3\n[ \"$PATH\" = '{READER_PATH}' ] || exit 4\n\
             [ \"$1\" = '--age-plugin=identity-v1' ] || exit 5\necho launch >> '{}'\n\
             while IFS= read -r line; do [ \"$line\" = '-> done' ] && break; done\nIFS= read -r _\n\
             {phase_two}\nprintf -- '-> done\\n\\n'\n",
            launches.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    ReaderIdentities {
        native: Vec::new(),
        external: Some(se_plugin::Plugin {
            program: Some(script),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    }
}

#[cfg(unix)]
fn file_key_replies(keys: &[String]) -> String {
    keys.iter()
        .enumerate()
        .map(|(index, key)| {
            format!("printf -- '-> file-key {index}\\n{key}\\n'\nIFS= read -r _\nIFS= read -r _")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(unix)]
#[test]
fn hardware_reader_unwraps_a_whole_batch_in_one_plugin_session() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, keys) = sealed_with_file_keys(5);
    let identities = synthetic_plugin(dir.path(), &file_key_replies(&keys));
    let refs: Vec<&RawObject> = objects.iter().collect();
    let payloads = open_all(&refs, &identities).unwrap();
    assert_eq!(payloads.len(), 5);
    for (payload, object) in payloads.iter().zip(&objects) {
        assert_eq!(payload.context, object.context);
        assert_eq!(payload.fields["gently.prompt"], "private fixture content");
    }
    let launches = std::fs::read_to_string(dir.path().join("launches")).unwrap();
    assert_eq!(
        launches.lines().count(),
        1,
        "one user-presence prompt per batch"
    );
}

#[cfg(unix)]
#[test]
fn hardware_reader_rejects_keys_that_do_not_authenticate_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, mut keys) = sealed_with_file_keys(2);
    keys[1] = keys[0].clone();
    let identities = synthetic_plugin(dir.path(), &file_key_replies(&keys));
    let refs: Vec<&RawObject> = objects.iter().collect();
    assert!(open_all(&refs, &identities).is_err());
}

#[cfg(unix)]
#[test]
fn hardware_reader_stops_at_the_first_declined_unwrap() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, keys) = sealed_with_file_keys(3);
    // A declined prompt surfaces as `msg`; answering it would let the plugin
    // ask again for every remaining file.
    let declined = format!(
        "printf -- '-> msg\\nZGVjbGluZWQ\\n'\nIFS= read -r _ || exit 0\nIFS= read -r _\n{}",
        file_key_replies(&keys)
    );
    let identities = synthetic_plugin(dir.path(), &declined);
    let refs: Vec<&RawObject> = objects.iter().collect();
    let start = std::time::Instant::now();
    let error = open_all(&refs, &identities).err().unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    assert!(error.to_string().contains("no matching reader identity"));
}

#[cfg(unix)]
#[test]
fn hardware_reader_requires_a_key_for_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, keys) = sealed_with_file_keys(2);
    let identities = synthetic_plugin(dir.path(), &file_key_replies(&keys[..1]));
    let refs: Vec<&RawObject> = objects.iter().collect();
    assert!(open_all(&refs, &identities).is_err());
}

#[cfg(unix)]
#[test]
fn hardware_reader_timeout_kills_stalled_plugin_without_returning_diagnostics() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("age-plugin-se");
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'synthetic-sensitive-diagnostic' >&2\nexec /bin/sleep 20\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let plugin = se_plugin::Plugin {
        program: Some(script),
        identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
    };
    let start = std::time::Instant::now();
    let error = se_plugin::unwrap_file_keys(&plugin, &[], std::time::Duration::from_millis(100))
        .err()
        .unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    assert!(error.to_string().contains("timed out"));
    assert!(!error.to_string().contains("synthetic-sensitive-diagnostic"));
}

#[cfg(unix)]
#[test]
fn hardware_reader_deadline_covers_descendant_pipes_after_parent_exits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("age-plugin-se");
    std::fs::write(
        &script,
        "#!/bin/sh\nwhile IFS= read -r line; do [ \"$line\" = '-> done' ] && break; done\n/bin/sleep 2 &\nexec /usr/bin/true\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let plugin = se_plugin::Plugin {
        program: Some(script),
        identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
    };
    let start = std::time::Instant::now();
    let result = se_plugin::unwrap_file_keys(&plugin, &[], std::time::Duration::from_millis(300));
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
    assert!(result.err().unwrap().to_string().contains("timed out"));
}

#[test]
fn mixed_reader_file_opens_software_objects_without_the_plugin() {
    let (object, ids, _) = object();
    let identities = ReaderIdentities {
        native: vec![Box::new(ids[0].clone())],
        external: Some(se_plugin::Plugin {
            program: Some(PathBuf::from("/nonexistent/age-plugin-se")),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    };
    let payloads = open_all(&[&object], &identities).unwrap();
    assert_eq!(payloads[0].context, object.context);
}

#[test]
fn inherited_reader_descriptor_loads_software_identity_in_memory() {
    let (object, identities, _) = object();
    let identity = &identities[0];
    let text = identity.to_string();
    let bytes = age::secrecy::ExposeSecret::expose_secret(&text)
        .as_bytes()
        .to_vec();
    let identities = load_identities_from_reader(bytes.as_slice()).unwrap();
    assert_eq!(
        open_all(&[&object], &identities).unwrap()[0].context,
        object.context
    );
}

#[test]
fn large_raw_payload_roundtrips_only_through_complete_manifest_chunks() {
    let (object, mut identities, verified) = object();
    let payload = "synthetic chunk payload".repeat(18_000);
    let reference = object.context.raw_ref.clone();
    let raw_objects = seal_chunked(
        &verified,
        object.context.clone(),
        BTreeMap::from([("gently.prompt".into(), payload.clone())]),
        BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
    )
    .unwrap();
    assert!(raw_objects.len() > 2);
    assert_eq!(raw_objects.last().unwrap().context.raw_ref, reference);
    assert!(raw_objects[..raw_objects.len() - 1]
        .iter()
        .all(|object| object.ciphertext_b64.len() <= MAX_CIPHERTEXT_BYTES.div_ceil(3) * 4));

    let reader = ReaderIdentities::from_native(vec![identities.remove(0)]);
    let objects: Vec<&RawObject> = raw_objects.iter().collect();
    let payloads = open_all(&objects, &reader).unwrap();
    let manifest = payloads.last().unwrap();
    let chunks = &payloads[..payloads.len() - 1];
    let assembled = assemble_chunked(manifest, chunks).unwrap();
    assert_eq!(assembled.fields["gently.prompt"], payload);
    assert_eq!(assembled.context.raw_ref, reference);

    assert!(assemble_chunked(manifest, &chunks[..chunks.len() - 1]).is_err());

    let mut corrupted_payloads = open_all(&objects, &reader).unwrap();
    let corrupted_manifest = corrupted_payloads.pop().unwrap();
    let encoded = corrupted_payloads[0]
        .fields
        .get_mut("gently.chunk_data")
        .unwrap();
    let mut first_chunk = STANDARD.decode(encoded.as_bytes()).unwrap();
    first_chunk[0] ^= 1;
    *encoded = STANDARD.encode(first_chunk);
    assert!(assemble_chunked(&corrupted_manifest, &corrupted_payloads).is_err());
}

fn fields_for_serialized_length(context: &RawContext, target: usize) -> BTreeMap<String, String> {
    let serialize = |value: String| {
        serde_json::to_vec(&RawPayload {
            version: VERSION,
            context: context.clone(),
            fields: BTreeMap::from([("gently.prompt".to_owned(), value)]),
            bindings: BTreeMap::from([(
                "gently.prompt".to_owned(),
                vec!["0123456789abcdef".to_owned()],
            )]),
        })
        .unwrap()
    };
    let empty_len = serialize(String::new()).len();
    assert!(target >= empty_len);
    let value = "x".repeat(target - empty_len);
    assert_eq!(serialize(value.clone()).len(), target);
    BTreeMap::from([("gently.prompt".to_owned(), value)])
}

#[test]
fn serialized_plaintext_boundary_switches_to_complete_chunk_set() {
    let (_object, mut identities, verified) = object();
    let context = context();
    let fields = fields_for_serialized_length(&context, MAX_PLAINTEXT_BYTES);
    let ordinary = seal_chunked(
        &verified,
        context.clone(),
        fields,
        BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
    )
    .unwrap();
    assert_eq!(ordinary.len(), 1);

    let fields = fields_for_serialized_length(&context, MAX_PLAINTEXT_BYTES + 1);
    let expected_value_len = fields["gently.prompt"].len();
    let chunked = seal_chunked(
        &verified,
        context,
        fields,
        BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
    )
    .unwrap();
    assert!(chunked.len() > 2);
    let reader = ReaderIdentities::from_native(vec![identities.remove(0)]);
    let refs: Vec<&RawObject> = chunked.iter().collect();
    let mut payloads = open_all(&refs, &reader).unwrap();
    let manifest = payloads.pop().unwrap();
    assert_eq!(
        assemble_chunked(&manifest, &payloads).unwrap().fields["gently.prompt"].len(),
        expected_value_len
    );
}

#[test]
fn chunked_payload_accepts_exact_limit_and_rejects_one_byte_over() {
    let (_object, _identities, verified) = object();
    let context = context();
    let exact = fields_for_serialized_length(&context, MAX_CHUNKED_BYTES);
    let chunked = seal_chunked(
        &verified,
        context.clone(),
        exact,
        BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
    )
    .unwrap();
    assert_eq!(
        chunked.len(),
        MAX_CHUNKED_BYTES.div_ceil(RAW_CHUNK_BYTES) + 1
    );

    let over = fields_for_serialized_length(&context, MAX_CHUNKED_BYTES + 1);
    assert!(matches!(
        seal_chunked(
            &verified,
            context,
            over,
            BTreeMap::from([("gently.prompt".into(), vec!["0123456789abcdef".into()])]),
        ),
        Err(Error::Oversized("chunked raw payload"))
    ));
}

#[test]
fn mixed_reader_file_reports_oversized_software_objects_without_prompting() {
    let (object, ids, _) = object();
    let identities = ReaderIdentities {
        native: vec![Box::new(ids[0].clone())],
        external: Some(se_plugin::Plugin {
            program: Some(PathBuf::from("/nonexistent/age-plugin-se")),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    };
    // Reaching the plugin would fail to start it; the limit must fail first.
    let error = decrypt_all(&[object.ciphertext_b64.as_str()], &identities, 1).unwrap_err();
    assert!(matches!(error, Error::Oversized(_)), "{error}");
}

#[test]
fn encrypted_plugin_identity_is_rejected_before_native_reader_conversion() {
    use std::io::Write;
    let identity = age::plugin::Identity::default_for_plugin("se").unwrap();
    let encryptor = age::Encryptor::with_user_passphrase(age::secrecy::SecretString::from(
        "synthetic plugin identity passphrase",
    ));
    let mut encrypted = Vec::new();
    let mut writer = encryptor.wrap_output(&mut encrypted).unwrap();
    writer.write_all(identity.to_string().as_bytes()).unwrap();
    writer.finish().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic-plugin.identity.age");
    std::fs::write(&path, encrypted).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        &path,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .unwrap();
    let result = load_identities_with_passphrase(&path, "synthetic plugin identity passphrase");
    assert!(result.is_err());
    // This contains a default plugin reference, never a real hardware identity.
}

#[test]
fn locally_pinned_policy_rejects_owner_signed_same_epoch_forks() {
    let (_, manifest, pin, owner) = readers();
    let mut fork = manifest.clone();
    fork.readers[0].recipient = generate_device_identity().to_public().to_string();
    let signed = sign_manifest(fork.clone(), &owner).unwrap();
    assert!(VerifiedManifest::verify(&signed, &pin).is_err());
    fork.key_epoch += 1;
    assert!(VerifiedManifest::verify(&sign_manifest(fork, &owner).unwrap(), &pin).is_ok());
    assert_eq!(manifest_digest(&manifest).unwrap().len(), 64);
}

#[cfg(unix)]
#[test]
fn x25519_only_ciphertext_fails_fast_without_launching_se_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let (object, _, _) = object();
    let identities = synthetic_plugin(dir.path(), "");
    let error = open_all(&[&object], &identities).err().unwrap();
    assert!(error.to_string().contains("no matching reader identity"));
    assert!(!dir.path().join("launches").exists());
}

#[cfg(unix)]
#[test]
fn mixed_x25519_and_tag_ciphertext_forwards_only_se_stanzas_to_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, keys) = sealed_with_file_keys(1);
    let captured_stdin = dir.path().join("stdin.txt");
    let script = dir.path().join("age-plugin-se");
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -eu\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{}'\n  [ \"$line\" = '-> done' ] && break\ndone\nIFS= read -r _\n{}\nprintf -- '-> done\\n\\n'\n",
            captured_stdin.display(),
            file_key_replies(&keys),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let identities = ReaderIdentities {
        native: Vec::new(),
        external: Some(se_plugin::Plugin {
            program: Some(script),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    };
    let payloads = open_all(&[&objects[0]], &identities).unwrap();
    assert_eq!(payloads.len(), 1);
    let seen = std::fs::read_to_string(&captured_stdin).unwrap();
    assert!(!seen.contains("X25519"));
    assert!(!seen.contains("mlkem768x25519"));
    assert!(seen.contains("mlkem768p256tagv2"));
}

#[cfg(unix)]
#[test]
fn mixed_identity_fails_fast_on_tampered_ciphertext_without_launching_se_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let (mut object, ids, _) = object();
    let mut raw = decode_ciphertext(&object.ciphertext_b64).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 1;
    object.ciphertext_b64 = STANDARD.encode(raw);

    let script = dir.path().join("age-plugin-se");
    let launches = dir.path().join("launches");
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho launch >> '{}'\nexit 1\n",
            launches.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let identities = ReaderIdentities {
        native: vec![Box::new(ids[0].clone())],
        external: Some(se_plugin::Plugin {
            program: Some(script),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    };
    assert!(open_all(&[&object], &identities).is_err());
    assert!(!launches.exists());
}

#[cfg(unix)]
#[test]
fn hardware_reader_rejects_file_key_with_trailing_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, keys) = sealed_with_file_keys(1);
    let identities = synthetic_plugin(
        dir.path(),
        &format!(
            "printf -- '-> file-key 0 extra\\n{}\\n'\nIFS= read -r _\nIFS= read -r _",
            keys[0]
        ),
    );
    let error = open_all(&[&objects[0]], &identities).err().unwrap();
    assert!(error
        .to_string()
        .contains("malformed secure enclave reader response"));
}

#[cfg(unix)]
#[test]
fn oversized_phase_one_with_early_plugin_error_exits_fast_without_pipe_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let (objects, _) = sealed_with_file_keys(1);
    // Construct >128 KiB of phase-1 stanzas by repeating enough valid-tagged file entries
    // (> 64 KiB macOS pipe buffer) and make the plugin emit `-> error` before reading stdin.
    let single_headers =
        header_stanzas(&decode_ciphertext(&objects[0].ciphertext_b64).unwrap()).unwrap();
    let repeat_count = 200usize;
    assert!(
        se_plugin::estimated_se_stanzas_request_bytes(&single_headers) * repeat_count > 256 * 1024,
        "phase-1 request must exceed the 64 KiB OS pipe buffer"
    );
    let files: Vec<Vec<age_core::format::Stanza>> = (0..repeat_count)
        .map(|_| {
            single_headers
                .iter()
                .map(|s| age_core::format::Stanza {
                    tag: s.tag.clone(),
                    args: s.args.clone(),
                    body: s.body.clone(),
                })
                .collect()
        })
        .collect();
    use std::os::unix::fs::PermissionsExt;
    let script = dir.path().join("age-plugin-se");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf -- '-> error\\nZW0\\n'\n/bin/sleep 10\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let plugin = se_plugin::Plugin {
        program: Some(script),
        identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
    };
    let start = std::time::Instant::now();
    let err = se_plugin::unwrap_file_keys(&plugin, &files, std::time::Duration::from_secs(10))
        .err()
        .unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    assert!(err.to_string().contains("no matching reader identity"));
}

#[test]
fn batch_decryption_rejects_excess_object_count_and_caps_session_timeout() {
    let (object, ids, _) = object();
    let identities = ReaderIdentities::from_native(vec![ids[0].clone()]);
    let too_many = vec![object.ciphertext_b64.as_str(); MAX_BATCH_OBJECTS + 1];
    let error = decrypt_all(&too_many, &identities, MAX_PLAINTEXT_BYTES).unwrap_err();
    assert!(matches!(error, Error::Oversized("raw decryption batch")));
    assert_eq!(
        se_plugin::session_timeout(100_000),
        std::time::Duration::from_secs(120)
    );
}

#[test]
fn sealed_blob_roundtrips_above_raw_object_limit_and_enforces_expiry_and_size() {
    let (_obj, ids, verified) = object();
    let identities = ReaderIdentities::from_native(vec![ids[0].clone()]);
    let big_payload = vec![0x5au8; 1_200_000];
    let sealed = seal_blob(&verified, &big_payload).unwrap();
    let decrypted = decrypt_blobs(&[sealed.as_slice()], &identities, big_payload.len()).unwrap();
    assert_eq!(decrypted.len(), 1);
    assert_eq!(&*decrypted[0], &big_payload);

    let oversize = vec![0u8; MAX_SEALED_BLOB_PLAINTEXT_BYTES + 1];
    assert!(matches!(
        seal_blob(&verified, &oversize).unwrap_err(),
        Error::Oversized("sealed blob plaintext")
    ));

    let owner = OwnerKey::generate();
    let mut expired_manifest = verified.manifest().clone();
    expired_manifest.expires_unix_secs = 1;
    let signed_expired = sign_manifest(expired_manifest, &owner).unwrap();
    let pin = TrustPin {
        tenant_id: signed_expired.manifest.tenant_id.clone(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: signed_expired.manifest.key_epoch,
        manifest_digest: manifest_digest(&signed_expired.manifest).unwrap(),
    };
    let verified_expired = VerifiedManifest::verify_at(&signed_expired, &pin, 0).unwrap();
    assert!(seal_blob(&verified_expired, b"synthetic").is_err());
    assert_eq!(random_hex_id().unwrap().len(), 32);
}

#[cfg(unix)]
#[test]
fn open_all_with_extra_blobs_unwraps_objects_and_blobs_in_one_plugin_session() {
    let dir = tempfile::tempdir().unwrap();
    let (all_objects, all_keys) = sealed_with_file_keys(2);
    let blob_ciphertext = decode_ciphertext(&all_objects[1].ciphertext_b64).unwrap();

    use std::os::unix::fs::PermissionsExt;
    let script = dir.path().join("age-plugin-se");
    let count_file = dir.path().join("launches");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -eu\necho 1 >> '{}'\nwhile IFS= read -r line; do [ \"$line\" = '-> done' ] && break; done\nIFS= read -r _\n{}\nprintf -- '-> done\\n\\n'\n",
            count_file.display(),
            file_key_replies(&all_keys),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let identities = ReaderIdentities {
        native: Vec::new(),
        external: Some(se_plugin::Plugin {
            program: Some(script),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    };
    let (opened_objs, opened_blobs) = open_all_with_extra_blobs(
        &[&all_objects[0]],
        &[blob_ciphertext.as_slice()],
        MAX_PLAINTEXT_BYTES,
        &identities,
    )
    .unwrap();
    assert_eq!(opened_objs.len(), 1);
    assert_eq!(opened_blobs.len(), 1);
    assert_eq!(opened_objs[0].context, all_objects[0].context);
    let decoded_blob: RawPayload = serde_json::from_slice(&opened_blobs[0]).unwrap();
    assert_eq!(decoded_blob.context, all_objects[1].context);
    let launch_lines = std::fs::read_to_string(&count_file).unwrap();
    assert_eq!(launch_lines.lines().count(), 1);
}

#[cfg(unix)]
#[test]
fn se_plugin_rejects_oversized_stanza_body_fast() {
    let plugin = se_plugin::Plugin {
        program: Some(std::path::PathBuf::from("/bin/false")),
        identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
    };
    let oversized_stanza = vec![age_core::format::Stanza {
        tag: "p256tag".to_string(),
        args: vec!["tag".to_string()],
        body: vec![0u8; 5000],
    }];
    let err = se_plugin::unwrap_file_keys(
        &plugin,
        &[oversized_stanza],
        std::time::Duration::from_secs(1),
    )
    .err()
    .unwrap();
    assert!(matches!(err, Error::Oversized(_)));
}

#[cfg(unix)]
#[test]
fn bulk_stanza_unwrap_exceeds_query_batch_cap_in_one_plugin_session() {
    let dir = tempfile::tempdir().unwrap();
    let count = MAX_BATCH_OBJECTS + 76; // 1100 > 1024
    let (all_objects, all_keys) = sealed_with_file_keys(count);

    // Query batch API MUST preserve its strict MAX_BATCH_OBJECTS cap.
    let too_many_refs: Vec<&str> = all_objects
        .iter()
        .map(|o| o.ciphertext_b64.as_str())
        .collect();
    let dummy_ids = ReaderIdentities::from_native(Vec::new());
    assert!(matches!(
        decrypt_all(&too_many_refs, &dummy_ids, MAX_PLAINTEXT_BYTES).unwrap_err(),
        Error::Oversized("raw decryption batch")
    ));

    use std::os::unix::fs::PermissionsExt;
    let script = dir.path().join("age-plugin-se");
    let count_file = dir.path().join("launches");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nset -eu\necho 1 >> '{}'\nwhile IFS= read -r line; do [ \"$line\" = '-> done' ] && break; done\nIFS= read -r _\n{}\nprintf -- '-> done\\n\\n'\n",
            count_file.display(),
            file_key_replies(&all_keys),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let identities = ReaderIdentities {
        native: Vec::new(),
        external: Some(se_plugin::Plugin {
            program: Some(script),
            identities: vec![Zeroizing::new("synthetic-hardware-identity".into())],
        }),
    };

    let stanzas: Vec<BulkStanzas> = all_objects
        .iter()
        .map(|obj| extract_bulk_stanzas(obj).unwrap())
        .collect();
    let unwrapped = unwrap_bulk_stanzas(stanzas, &identities).unwrap();
    assert_eq!(unwrapped.len(), count);
    for (idx, (obj, key)) in all_objects.iter().zip(unwrapped.iter()).enumerate() {
        let opened = open_with_bulk_key(obj, key.as_ref(), &identities).unwrap();
        assert_eq!(opened.context, obj.context, "object {idx}");
    }
    let launch_lines = std::fs::read_to_string(&count_file).unwrap();
    assert_eq!(launch_lines.lines().count(), 1);
}

#[test]
fn bulk_stanzas_estimates_se_request_bytes_only_for_se_tags() {
    let (native_obj, _, _) = object();
    let native_bulk = extract_bulk_stanzas(&native_obj).unwrap();
    assert_eq!(native_bulk.estimated_se_request_bytes(), 0);

    let (se_objs, _) = sealed_with_file_keys(1);
    let se_bulk = extract_bulk_stanzas(&se_objs[0]).unwrap();
    assert!(se_bulk.estimated_se_request_bytes() > 0);
}

#[test]
fn oversized_age_header_or_excess_stanzas_fails_quickly_without_quadratic_scan() {
    let start = std::time::Instant::now();
    let mut header = b"age-encryption.org/v1\n-> X25519 ".to_vec();
    header.extend(std::iter::repeat_n(b'a', 500_000));
    header.extend_from_slice(b"\n--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\npayload");
    assert!(validate_age_header_bounds(&header).is_err());
    assert!(validate_sealed_blob_ciphertext(&header).is_err());
    assert!(
        start.elapsed() < std::time::Duration::from_millis(200),
        "oversized header took {:?}",
        start.elapsed()
    );

    let mut many_stanzas = b"age-encryption.org/v1\n".to_vec();
    for _ in 0..(MAX_AGE_STANZAS + 1) {
        many_stanzas.extend_from_slice(b"-> X25519 AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n");
    }
    many_stanzas.extend_from_slice(b"--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\npayload");
    assert!(validate_age_header_bounds(&many_stanzas).is_err());
}

#[test]
fn seal_chunked_handles_empty_bindings_and_assemble_rejects_extra_fields() {
    let (ids, manifest, pin, owner) = readers();
    let verified =
        VerifiedManifest::verify(&sign_manifest(manifest, &owner).unwrap(), &pin).unwrap();
    let reader = ReaderIdentities::from_native(vec![ids.into_iter().next().unwrap()]);
    let ctx = context();
    let big = "a".repeat(300_000);
    let objs = seal_chunked(
        &verified,
        ctx.clone(),
        BTreeMap::from([("gently.tool_response".into(), big.clone())]),
        BTreeMap::new(),
    )
    .unwrap();
    assert!(objs.len() > 2);
    let opened = open_all(&objs.iter().collect::<Vec<_>>(), &reader).unwrap();
    let (manifest_payload, chunks) = opened.split_last().unwrap();
    assert!(manifest_payload.bindings.is_empty());
    let reassembled = assemble_chunked(manifest_payload, chunks).unwrap();
    assert_eq!(reassembled.fields["gently.tool_response"], big);

    let mut opened_smuggled = open_all(&objs.iter().collect::<Vec<_>>(), &reader).unwrap();
    let mut smuggled_manifest = opened_smuggled.pop().unwrap();
    smuggled_manifest
        .fields
        .insert("gently.extra".into(), "smuggled".into());
    assert!(assemble_chunked(&smuggled_manifest, &opened_smuggled).is_err());

    let mut opened_chunk_tamper = open_all(&objs.iter().collect::<Vec<_>>(), &reader).unwrap();
    let clean_manifest = opened_chunk_tamper.pop().unwrap();
    opened_chunk_tamper[0]
        .fields
        .insert("gently.extra".into(), "smuggled".into());
    assert!(assemble_chunked(&clean_manifest, &opened_chunk_tamper).is_err());
}

#[cfg(unix)]
#[test]
fn load_identities_rejects_permissive_mode_and_symlinks() {
    use age::secrecy::ExposeSecret;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let id = generate_device_identity();
    let open_path = dir.path().join("open.agekey");
    std::fs::write(&open_path, id.to_string().expose_secret()).unwrap();
    std::fs::set_permissions(&open_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_identities(&open_path).is_err());

    let strict_path = dir.path().join("strict.agekey");
    std::fs::write(&strict_path, id.to_string().expose_secret()).unwrap();
    std::fs::set_permissions(&strict_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link_path = dir.path().join("link.agekey");
    std::os::unix::fs::symlink(&strict_path, &link_path).unwrap();
    assert!(load_identities(&link_path).is_err());
}

#[test]
fn pq_identities_are_default_and_roundtrip_through_passphrase_protection() {
    use age::secrecy::ExposeSecret;
    let (recipient, secret) = generate_identity();
    assert!(
        recipient.starts_with("age1pq1"),
        "new software recipients must default to PQ hybrid: {recipient}"
    );
    assert!(secret.expose_secret().starts_with("AGE-SECRET-KEY-PQ-"));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pq-reader.age");
    let (enc_recipient, encrypted) =
        generate_encrypted_identity("synthetic pq test passphrase").unwrap();
    assert!(enc_recipient.starts_with("age1pq1"));
    std::fs::write(&path, encrypted).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let loaded = load_identities_with_passphrase(&path, "synthetic pq test passphrase").unwrap();
    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: VERSION,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 9_007_199_254_740_991,
        readers: vec![
            Recipient {
                device_id: "pq-sw".into(),
                key_id: "k1".into(),
                recipient: enc_recipient,
            },
            Recipient {
                device_id: "pq-se".into(),
                key_id: "k2".into(),
                recipient: TEST_TAGPQ_RECIPIENT.into(),
            },
        ],
    };
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: manifest_digest(&manifest).unwrap(),
    };
    let verified =
        VerifiedManifest::verify(&sign_manifest(manifest, &owner).unwrap(), &pin).unwrap();
    let ctx = RawContext {
        key_epoch: 1,
        ..context()
    };
    let (fields, bindings) = payload_fields();
    let sealed = seal(&verified, ctx.clone(), fields.clone(), bindings).unwrap();
    let stanzas = header_stanzas(&decode_ciphertext(&sealed.ciphertext_b64).unwrap()).unwrap();
    assert!(stanzas.iter().any(|s| s.tag == "mlkem768x25519"));
    assert!(stanzas.iter().any(|s| s.tag == "mlkem768p256tagv2"));
    let opened = open(&sealed, &ctx, &loaded).unwrap();
    assert_eq!(opened.fields, fields);
}

#[test]
fn classic_x25519_and_tag_recipients_remain_supported_for_existing_epochs() {
    use age::secrecy::ExposeSecret;
    let classic = DeviceIdentity::generate_classic();
    let classic_recipient = classic.to_public().to_string();
    assert!(classic_recipient.starts_with("age1"));
    assert!(!classic_recipient.starts_with("age1pq1"));
    let parsed: DeviceIdentity = classic.to_string().expose_secret().parse().unwrap();
    assert_eq!(parsed.to_public().to_string(), classic_recipient);

    let owner = OwnerKey::generate();
    let manifest = Manifest {
        version: VERSION,
        tenant_id: "personal".into(),
        key_epoch: 1,
        expires_unix_secs: 9_007_199_254_740_991,
        readers: vec![
            Recipient {
                device_id: "legacy-sw".into(),
                key_id: "k1".into(),
                recipient: classic_recipient,
            },
            Recipient {
                device_id: "legacy-se".into(),
                key_id: "k2".into(),
                recipient: TEST_CLASSIC_TAG_RECIPIENT.into(),
            },
        ],
    };
    let pin = TrustPin {
        tenant_id: "personal".into(),
        owner_verify_key_b64: owner.verification_key_b64(),
        min_epoch: 1,
        manifest_digest: manifest_digest(&manifest).unwrap(),
    };
    let verified =
        VerifiedManifest::verify(&sign_manifest(manifest, &owner).unwrap(), &pin).unwrap();
    let ctx = RawContext {
        key_epoch: 1,
        ..context()
    };
    let (fields, bindings) = payload_fields();
    let sealed = seal(&verified, ctx.clone(), fields.clone(), bindings).unwrap();
    let stanzas = header_stanzas(&decode_ciphertext(&sealed.ciphertext_b64).unwrap()).unwrap();
    assert!(stanzas.iter().any(|s| s.tag == "X25519"));
    assert!(stanzas.iter().any(|s| s.tag == "p256tagv2"));
    let opened = open(&sealed, &ctx, &ReaderIdentities::from_native(vec![parsed])).unwrap();
    assert_eq!(opened.fields, fields);
}

#[test]
fn mixed_pq_and_classic_recipients_are_rejected_at_manifest_validation() {
    let pq = generate_device_identity().to_public().to_string();
    let classic = DeviceIdentity::generate_classic().to_public().to_string();
    let owner = OwnerKey::generate();
    for pair in [
        [pq.clone(), classic.clone()],
        [pq.clone(), TEST_CLASSIC_TAG_RECIPIENT.to_string()],
        [TEST_TAGPQ_RECIPIENT.to_string(), classic],
    ] {
        let manifest = Manifest {
            version: VERSION,
            tenant_id: "personal".into(),
            key_epoch: 1,
            expires_unix_secs: 9_007_199_254_740_991,
            readers: vec![
                Recipient {
                    device_id: "r1".into(),
                    key_id: "k1".into(),
                    recipient: pair[0].clone(),
                },
                Recipient {
                    device_id: "r2".into(),
                    key_id: "k2".into(),
                    recipient: pair[1].clone(),
                },
            ],
        };
        let err = sign_manifest(manifest, &owner).unwrap_err();
        assert!(
            err.to_string().contains("mix post-quantum and classic"),
            "unexpected error for mixed pair: {err}"
        );
        assert!(encrypt_bytes(&pair, b"synthetic").is_err());
    }
}
