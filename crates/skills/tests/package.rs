use serde_json::{Value, json};
use skills::{Error, MAX_BYTES, Package};

const SAMPLE: &[u8] = include_bytes!("../../../spec/fixtures/skills/code-review.json");
const DIGEST: &str = "sha256:1164a13f6398ccb9d526dfee8e1063c8425a1dce3bb5f4e086f1caad4986e940";

fn sample() -> Value {
    serde_json::from_slice(SAMPLE).unwrap()
}

fn parse(value: &Value) -> Result<Package, Error> {
    Package::parse(&serde_json::to_vec(value).unwrap())
}

fn invalid(pointer: &str, replacement: Value) {
    let mut document = sample();
    *document.pointer_mut(pointer).unwrap() = replacement;
    assert!(
        parse(&document).is_err(),
        "accepted invalid field at {pointer}"
    );
}

#[test]
fn fixture_has_a_stable_identity_and_restores_only_from_exact_bytes() {
    let p = Package::parse(SAMPLE).unwrap();
    assert_eq!(p.name(), "code-review");
    assert_eq!(p.version(), "1.2.0");
    assert_eq!(p.digest(), DIGEST);
    assert_eq!(p.files()[0].path, "SKILL.md");
    assert_eq!(p.tools()[0].effect, "read");
    assert!(p.change_summary().contains("retry"));
    let restored = Package::restore(p.canonical(), DIGEST).unwrap();
    assert_eq!(restored.canonical(), p.canonical());
    assert!(matches!(
        Package::restore(SAMPLE, DIGEST),
        Err(Error::Integrity)
    ));
    assert!(matches!(
        Package::restore(p.canonical(), "wrong"),
        Err(Error::Integrity)
    ));
}

#[test]
fn exact_semver_and_explicit_lists_are_required() {
    for version in [
        "", "latest", "v1.2.0", "^1.2.0", "1.2", "1.2.*", "01.2.0", "1.2.0-01", "1.2.0 ",
        "git:main",
    ] {
        invalid("/metadata/version", json!(version));
    }
    let mut d = sample();
    d["metadata"].as_object_mut().unwrap().remove("version");
    assert!(parse(&d).is_err());
    d["metadata"]["version"] = json!("2.0.0-rc.1+build.8");
    d["spec"] = json!({"tools":[], "references":[]});
    d["files"] = json!([{"path":"SKILL.md", "content":"# 審查\n\n檢查測試。"}]);
    let minimal = parse(&d).unwrap();
    assert!(minimal.tools().is_empty());
    assert_eq!(minimal.version(), "2.0.0-rc.1+build.8");
    d["spec"].as_object_mut().unwrap().remove("tools");
    assert!(parse(&d).is_err());
}

#[test]
fn unordered_sets_and_line_endings_have_one_encoding() {
    let mut d = sample();
    d["spec"]["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"namespace":"archive","name":"read","effect":"read"}));
    d["spec"]["references"]
        .as_array_mut()
        .unwrap()
        .push(json!("references/intro.txt"));
    d["files"].as_array_mut().unwrap().push(
        json!({"path":"references/intro.txt","content":"[Start](checklist.md#retry)\nNotes.\n"}),
    );
    let p = parse(&d).unwrap();
    for pointer in ["/spec/references", "/spec/tools", "/files"] {
        d.pointer_mut(pointer)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .reverse();
    }
    d["files"][0]["content"] = json!("[Start](checklist.md#retry)\rNotes.\r\n");
    let reordered = parse(&d).unwrap();
    assert_eq!(p.canonical(), reordered.canonical());
    assert_eq!(p.digest(), reordered.digest());
}

#[test]
fn changing_one_reviewed_input_changes_the_digest() {
    for (field, next) in [
        ("/metadata/name", "pull-review"),
        ("/metadata/version", "1.2.1"),
        ("/metadata/changeSummary", "A new summary"),
        ("/files/0/content", "Keep whitespace.  \n"),
        ("/files/1/content", "Revised checklist"),
        ("/spec/tools/0/namespace", "archive"),
        ("/spec/tools/0/name", "read_files"),
    ] {
        let mut d = sample();
        *d.pointer_mut(field).unwrap() = json!(next);
        let changed = parse(&d).unwrap();
        assert_ne!(changed.digest(), DIGEST, "{field}");
        assert!(Package::restore(changed.canonical(), DIGEST).is_err());
    }
    let mut d = sample();
    d["spec"]["tools"] = json!([]);
    assert_ne!(parse(&d).unwrap().digest(), DIGEST);
}

#[test]
fn ambiguous_or_unsupported_file_paths_and_incomplete_packages_are_rejected() {
    let mut d = sample();
    d["files"][0]["content"] = json!("Inspect the declared checklist.");
    for path in [
        "skill.md",
        "SKILL.md",
        "checklist.md",
        "references/../private.md",
        "references/./a.md",
        "references/file.md/",
        "references//empty.md",
        "references/a\\b.md",
        "/references/a.md",
        "C:/x.md",
        "references/a.md ",
        "references/a.md\n",
        "references/A.md",
        "references/а.md",
        "references/%2ea.md",
        "references/con.md",
        "references/lpt9/doc.md",
        "references/.env",
        "references/a.sh",
        "references/a.py",
        "references/a.js.md",
        "references/secret.txt\0.md",
    ] {
        d["files"][1]["path"] = json!(path);
        d["spec"]["references"][0] = json!(path);
        assert!(parse(&d).is_err(), "accepted path {path:?}");
    }
    let root = &sample()["files"][0];
    let doc = &sample()["files"][1];
    for files in [
        json!([]),
        json!([root]),
        json!([doc]),
        json!([root, root]),
        json!([root, doc, doc]),
    ] {
        invalid("/files", files);
    }
    invalid("/spec/references", json!([]));
    invalid("/spec/references", json!(["references/a.md"]));
    invalid(
        "/spec/references",
        json!(["references/checklist.md", "references/checklist.md"]),
    );
}

#[test]
fn links_resolve_only_inside_the_declared_package() {
    for text in [
        "[read](references/missing.md)",
        "[read](../notes.md)",
        "[read](/etc/hosts)",
        "[read](//external/file.md)",
        "[read](file:/sensitive)",
        "[read](#bad?query)",
        "[read](javascript:alert)",
        "[read](data:text/plain,hello)",
        "[read](https&#58;//example.invalid)",
        "[read](%2e%2e/x.md)",
        "[unused]: ../private.txt",
        "[read][ref]\n\n[ref]: /outside",
        "![image](references/checklist.md)",
        "<a href='/outside'>read</a>",
    ] {
        invalid("/files/0/content", json!(text));
    }
    invalid("/files/1/content", json!("[read](../SKILL.md)"));
    let mut d = sample();
    d["files"][0]["content"] =
        json!("[read][ref]\n\n[ref]: references/checklist.md#retry-checklist");
    assert!(parse(&d).is_ok());
}

#[test]
fn no_executable_payloads_credentials_or_raw_diagnostics() {
    for text in [
        "#!/bin/sh\necho example",
        "~~~python\npass\n~~~",
        "<script>void 0</script>",
        "Bearer fixture-only",
        "token = synthetic",
        "api_key&#58; fixture",
        "b**earer** fixture-only",
        "-----BEGIN PRIVATE KEY-----",
        "abc\0hidden",
        "misleading\u{202e}path",
        "https://example.invalid/test",
    ] {
        for field in [
            "/files/0/content",
            "/files/1/content",
            "/metadata/changeSummary",
        ] {
            invalid(field, json!(text));
        }
    }
    let doc = std::str::from_utf8(SAMPLE)
        .unwrap()
        .replace("Retry checklist", r"to\u006ben: synthetic");
    let err = Package::parse(doc.as_bytes()).err().unwrap();
    assert_eq!(err, Error::Content);
    assert!(!format!("{err:?} {err}").contains("synthetic"));
}

#[test]
fn duplicate_fields_unsupported_shapes_and_forged_authority_are_rejected() {
    let raw = std::str::from_utf8(SAMPLE).unwrap();
    for (marker, injection) in [
        ("\"kind\":", "\"kind\":\"Agent\","),
        ("\"version\":", r#""\u0076ersion":"0.1.0","#),
        ("\"path\":", "\"path\":\"other\","),
        ("\"effect\":", "\"effect\":\"write\","),
        ("\"metadata\":", "\"approved\":true,"),
        ("\"name\":", "\"tenant\":\"other\","),
        ("\"tools\":", "\"permissions\":[\"admin\"],"),
        ("\"content\":", "\"executable\":true,"),
        ("\"namespace\":", "\"target\":\"remote\","),
    ] {
        let doc = raw.replacen(marker, &format!("{injection}{marker}"), 1);
        assert!(Package::parse(doc.as_bytes()).is_err());
    }
    invalid("/metadata", json!(["code-review", "1.2.0", "summary"]));
    invalid("/kind", json!("Agent"));
    invalid("/metadata/name", json!("../bad"));
    invalid("/spec/tools/0/effect", json!("write"));
    invalid("/spec/tools/0/name", json!("*"));
    invalid("/spec/tools/0/namespace", json!("direct/route"));
    let tool = &sample()["spec"]["tools"][0];
    invalid("/spec/tools", json!([tool, tool]));
    assert!(Package::parse(&[SAMPLE, SAMPLE].concat()).is_err());
    assert!(Package::parse(&[0xff]).is_err());
}

#[test]
fn bounded_utf8_and_list_sizes() {
    let mut padded = SAMPLE.to_vec();
    padded.resize(MAX_BYTES, b' ');
    assert!(Package::parse(&padded).is_ok());
    padded.push(b' ');
    assert!(Package::parse(&padded).is_err());
    let mut d = sample();
    d["files"][0]["content"] = json!("甲".repeat(32768));
    assert!(parse(&d).is_ok());
    invalid("/files/0/content", json!("甲".repeat(32769)));
    invalid("/files/1/content", json!("  \n"));
    invalid("/metadata/changeSummary", json!(" "));
    let tools: Vec<_> = (0..65)
        .map(|i| json!({"namespace":"a","name":format!("read{i}"),"effect":"read"}))
        .collect();
    invalid("/spec/tools", json!(tools));
}

#[test]
fn declared_paths_are_reviewed_even_when_the_text_stays_the_same() {
    let mut d = sample();
    d["files"][0]["content"] = json!("Inspect the declared checklist.");
    let before = parse(&d).unwrap();
    let next = "references/guides/checklist.md";
    d["files"][1]["path"] = json!(next);
    d["spec"]["references"][0] = json!(next);
    let after = parse(&d).unwrap();
    assert_eq!(before.files()[1].content, after.files()[1].content);
    assert_ne!(before.digest(), after.digest());

    d["files"][1]["content"] = json!("Inspect this [detail](details.txt).");
    assert!(parse(&d).is_err());
    let detail = "references/guides/details.txt";
    d["spec"]["references"] = json!([next, detail]);
    d["files"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path":detail,"content":"Read only."}));
    assert!(parse(&d).is_ok());
}
