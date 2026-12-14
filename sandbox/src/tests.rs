use super::*;
use kubernetes::deny_only;

fn job() -> Job {
    Job {
        backend: Backend::Local,
        command: vec![
            "echo".into(),
            "--volume".into(),
            "/:/host".into(),
            "$(uname)".into(),
        ],
        cpus: 1,
        memory_mib: 512,
        image: ALPINE.into(),
        timeout: 60,
        startup_timeout: 90,
    }
}

fn cluster() -> Kubernetes {
    Kubernetes {
        context: "trial".into(),
        namespace: "isolated".into(),
        runtime_class: "kata".into(),
    }
}

#[test]
fn only_explicit_digest_images_are_accepted() {
    for image in [
        "./rootfs",
        "/tmp/a.img",
        "--remote",
        "docker.io/library/alpine:latest",
        "reg.example/app@sha256:0",
    ] {
        assert!(!pinned_image(image));
    }
    assert!(!pinned_image(&ALPINE.replace("library", "..")));
    assert!(pinned_image(ALPINE));
    let mut j = job();
    j.cpus = 0;
    assert!(j.plan().is_err());
    j.cpus = 1;
    j.timeout = u32::MAX;
    assert!(j.plan().is_err());
}

#[test]
fn local_is_private_and_does_not_parse_guest_arguments_as_flags() {
    let j = job();
    let plan = j.plan().unwrap();
    let args = plan["create"].as_array().unwrap();
    for flag in [
        "--local",
        "--no-net",
        "restricted",
        "--max-duration",
        "65534:65534",
    ] {
        assert!(args.contains(&json!(flag)));
    }
    for flag in ["--volume", "--remote", "--idle-timeout", "--replace"] {
        assert!(!args.contains(&json!(flag)));
    }
    for driver in [
        local::Local.exec(&j, "example"),
        cluster().exec(&j, "example"),
    ] {
        let args: Vec<_> = driver
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert_eq!(
            &args[args.len() - 5..],
            ["--", "echo", "--volume", "/:/host", "$(uname)"]
        );
    }
}

#[test]
fn no_implicit_cluster_or_namespace() {
    let mut k = cluster();
    k.context.clear();
    assert!(k.validate().is_err());
    k = cluster();
    k.namespace = "".into();
    assert!(k.validate().is_err());
    k.namespace = "--namespace=default".into();
    assert!(k.validate().is_err());
}

#[test]
fn network_policy_requires_both_directions_and_rejects_additional_grants() {
    let mut deny = json!({"spec":{"podSelector":{},"policyTypes":["Ingress","Egress"]}});
    assert!(deny_only(&json!({"items":[deny]})));
    for grant in [json!({"ingress":[{}]}), json!({"egress":[{}]})] {
        assert!(!deny_only(&json!({"items":[deny,{"spec":grant}]})));
    }
    deny["spec"]["policyTypes"] = json!(["Egress"]);
    assert!(!deny_only(&json!({"items":[deny]})));
    assert!(!deny_only(&json!({"items":[]})));
}

#[test]
fn kata_verifies_the_controller_owned_pod_before_exec() {
    let k = cluster();
    let j = job();
    let manifest = k.plan(&j, "id")["manifest"].clone();
    assert_eq!(manifest["spec"]["service"], false);
    assert_eq!(manifest["spec"]["shutdownPolicy"], "Delete");
    assert_eq!(
        manifest["spec"]["podTemplate"]["spec"]["activeDeadlineSeconds"],
        180
    );
    assert!(!manifest.to_string().contains("$(uname)"));
    let mut pod = manifest["spec"]["podTemplate"].clone();
    pod["metadata"]["ownerReferences"] = json!([{"controller":true,"kind":"Sandbox","uid":"abc"}]);
    k.verify_pod(&pod, "abc", &j).unwrap();
    assert!(k.verify_pod(&pod, "different", &j).is_err());
    for (field, value) in [
        ("/spec/runtimeClassName", json!("runc")),
        ("/spec/automountServiceAccountToken", json!(true)),
        ("/spec/volumes/0", json!({"hostPath":{"path":"/host"}})),
        ("/spec/containers/0/image", json!("other")),
        (
            "/spec/containers/0/securityContext/capabilities/drop",
            json!([]),
        ),
    ] {
        let mut changed = pod.clone();
        *changed.pointer_mut(field).unwrap() = value;
        assert!(k.verify_pod(&changed, "abc", &j).is_err(), "{field}");
    }
    pod["spec"]["containers"][0]["securityContext"]["runAsUser"] = json!(0);
    assert!(k.verify_pod(&pod, "abc", &j).is_err());
}
