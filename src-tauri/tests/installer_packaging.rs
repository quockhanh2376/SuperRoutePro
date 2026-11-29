use serde_json::Value;

fn read_json(path: &str) -> Value {
    let content = std::fs::read_to_string(path).expect("json file should be readable");
    serde_json::from_str(&content).expect("json file should parse")
}

#[test]
fn installer_packaging_bundles_required_sidecars() {
    let tauri_config = read_json("tauri.conf.json");
    let package_json = read_json("../package.json");
    let cargo_toml = std::fs::read_to_string("Cargo.toml").expect("Cargo.toml should be readable");
    let installer_hooks =
        std::fs::read_to_string("installer-hooks.nsh").expect("installer hooks should be readable");

    let external_bins = tauri_config["bundle"]["externalBin"]
        .as_array()
        .expect("bundle.externalBin should be configured");
    let external_bin_values: Vec<&str> = external_bins
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("bundle.externalBin entries should be strings")
        })
        .collect();
    assert!(
        external_bin_values.contains(&"binaries/SuperRouteRepairBroker"),
        "repair broker sidecar should be bundled with the installer"
    );
    assert!(
        external_bin_values.contains(&"binaries/SuperRouteService"),
        "route persistence service sidecar should be bundled with the installer"
    );
    assert_eq!(
        external_bin_values.len(),
        2,
        "the release bundle should stage both the repair broker and route persistence service sidecars"
    );

    let bundle_targets = tauri_config["bundle"]["targets"]
        .as_array()
        .expect("bundle.targets should be an array");
    assert_eq!(
        bundle_targets
            .iter()
            .map(|value| value.as_str().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec!["nsis"],
        "release packaging should only ship the installer path used for the elevated repair broker flow"
    );

    let before_build_command = tauri_config["build"]["beforeBuildCommand"]
        .as_str()
        .expect("beforeBuildCommand should be configured");
    assert!(
        before_build_command.contains("prepare:repair-sidecars"),
        "tauri build should prepare the repair sidecars before bundling"
    );

    let prepare_script = package_json["scripts"]["prepare:repair-sidecars"]
        .as_str()
        .expect("package.json should define prepare:repair-sidecars");
    assert!(
        prepare_script.contains("prepare-repair-sidecars.ps1"),
        "prepare:repair-sidecars should build and stage the repair sidecars"
    );
    assert!(
        cargo_toml.contains("default-run = \"SuperRoute\""),
        "Cargo.toml should mark SuperRoute as the main bundle binary when sidecar bins are present"
    );

    assert!(
        installer_hooks.contains("NSIS_HOOK_POSTINSTALL")
            && installer_hooks.contains("SuperRouteRepairBroker.exe\" --handoff"),
        "the installer should start the repair broker in handoff mode so the first app launch is unlocked"
    );
    assert!(
        !installer_hooks.contains("sc.exe\" create"),
        "installer hooks should not install a placeholder Windows service"
    );
    assert!(
        installer_hooks.contains("NSIS_HOOK_PREUNINSTALL"),
        "installer hooks should clean up the route service before uninstall removes the binaries"
    );
    assert!(
        installer_hooks.contains("SuperRouteProRouteService"),
        "installer hooks should stop or delete the installed route service during update/uninstall"
    );
    assert!(
        installer_hooks.contains("SuperRouteRepairBroker.exe"),
        "installer hooks should terminate SuperRouteRepairBroker.exe before replacing or removing files"
    );
    assert!(
        installer_hooks.contains("!insertmacro STOP_REPAIR_AND_ROUTE_SERVICE preinstall")
            && installer_hooks.contains("!insertmacro STOP_REPAIR_AND_ROUTE_SERVICE preuninstall"),
        "installer hooks should stop broker and poll service stop with distinct labels in both PREINSTALL and PREUNINSTALL"
    );
    assert!(
        installer_hooks.contains("IntCmp $R0 20"),
        "installer hooks should bound service stop polling to 10 seconds (20 x 500ms)"
    );

    let release_csp = tauri_config["app"]["security"]["csp"]
        .as_str()
        .expect("release security.csp should be a non-null string");
    assert!(
        release_csp.contains("default-src 'self'") && release_csp.contains("connect-src"),
        "release CSP should restrict default-src and allow Tauri IPC connect-src"
    );
    assert!(
        !release_csp.contains("localhost:1420") && !release_csp.contains("ws://"),
        "devCsp origins must not leak into release CSP"
    );

    let prepare_ps1 = std::fs::read_to_string("../scripts/prepare-repair-sidecars.ps1")
        .expect("prepare-repair-sidecars.ps1 should be readable");
    assert!(
        prepare_ps1.contains("Length -le 0"),
        "prepare-repair-sidecars.ps1 must fail when a built or staged sidecar is 0 bytes"
    );
}
