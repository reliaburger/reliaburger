//! What a discovery checkpoint promises to keep across a reboot.
//!
//! The reboot lane (`oci_crash::actual_bun_kernel_discovery_host_reboot`)
//! copies `discovery.json` while Bun is still running, cuts the power, and
//! compares the file after the boot with its copy. It lives here, away from
//! that Linux-only binary, so the portable suite tests the comparison.

/// `checkpoint` (a parsed `discovery.json`) as the obligations a reboot must
/// not erase: everything in it but each backend's `healthy`.
///
/// A backend's health is the last probe's result, not an obligation. Bun
/// registers a backend with a `port` unhealthy and journals the first probe
/// that connects (#634), which can land between the lane's copy and the
/// power cut (#3200). The journal's own transition rules let it change
/// freely, and after a reboot Bun withdraws the service and probes a new
/// instance from scratch, so nothing depends on the value that was on disk.
pub fn durable_obligations(checkpoint: &serde_json::Value) -> serde_json::Value {
    let mut obligations = checkpoint.clone();
    let services = obligations["inventory"]["services"].as_array_mut();
    for service in services.into_iter().flatten() {
        let backends = service["entry"]["backends"].as_array_mut();
        for backend in backends.into_iter().flatten() {
            if let Some(fields) = backend.as_object_mut() {
                fields.remove("healthy");
            }
        }
    }
    obligations
}

#[cfg(test)]
mod tests {
    use super::durable_obligations;

    /// The checkpoint of the run that failed on 24 December 2026 (#3200), as
    /// the prepare phase copied it, with the backend's health as given.
    fn checkpoint(healthy: bool) -> serde_json::Value {
        serde_json::json!({
            "schema": 4,
            "inventory": {
                "services": [{
                    "entry": {
                        "app_name": "reboot-vcnyxj",
                        "namespace": "default",
                        "namespace_id": 1455585218,
                        "app_id": 2139137984_u32,
                        "vip": "127.128.167.192",
                        "port": 8080,
                        "backends": [{
                            "instance_id": "default__reboot-vcnyxj-0",
                            "node_ip": "10.213.238.2",
                            "host_port": 8080,
                            "healthy": healthy,
                            "local": true
                        }],
                        "firewall_allow_from": null
                    },
                    "phase": "Owned"
                }],
                "references": [{
                    "service": {"namespace": "default", "name": "reboot-vcnyxj"},
                    "reference": {
                        "instance_id": "default__reboot-vcnyxj-0",
                        "generation": "693220574d2a5e0428335e9e714dec74",
                        "container_index": 0
                    },
                    "phase": "Held"
                }],
                "consumer": null
            }
        })
    }

    /// `checkpoint(false)` after `change` edited it.
    fn changed(change: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
        let mut after = checkpoint(false);
        change(&mut after);
        after
    }

    fn assert_erased(after: &serde_json::Value) {
        assert_ne!(
            durable_obligations(after),
            durable_obligations(&checkpoint(false))
        );
    }

    #[test]
    fn a_health_check_recorded_between_the_copy_and_the_cut_erases_nothing() {
        assert_eq!(
            durable_obligations(&checkpoint(true)),
            durable_obligations(&checkpoint(false))
        );
    }

    #[test]
    fn an_unchanged_checkpoint_keeps_its_obligations() {
        assert_eq!(
            durable_obligations(&checkpoint(false)),
            durable_obligations(&checkpoint(false))
        );
    }

    #[test]
    fn a_missing_service_is_an_erased_obligation() {
        assert_erased(&changed(|after| {
            after["inventory"]["services"] = serde_json::json!([]);
        }));
    }

    #[test]
    fn a_missing_backend_is_an_erased_obligation() {
        assert_erased(&changed(|after| {
            after["inventory"]["services"][0]["entry"]["backends"] = serde_json::json!([]);
        }));
    }

    #[test]
    fn a_missing_reference_is_an_erased_obligation() {
        assert_erased(&changed(|after| {
            after["inventory"]["references"] = serde_json::json!([]);
        }));
    }

    #[test]
    fn a_changed_allocation_or_phase_is_an_erased_obligation() {
        assert_erased(&changed(|after| {
            after["inventory"]["services"][0]["entry"]["vip"] = "127.128.167.193".into();
        }));
        assert_erased(&changed(|after| {
            after["inventory"]["services"][0]["phase"] = "Withdrawn".into();
        }));
        assert_erased(&changed(|after| {
            after["inventory"]["references"][0]["phase"] = "ReleaseAuthorised".into();
        }));
        assert_erased(&changed(|after| {
            after["inventory"]["references"][0]["reference"]["generation"] =
                "00000000000000000000000000000000".into();
        }));
    }

    #[test]
    fn a_backend_at_another_address_is_an_erased_obligation() {
        assert_erased(&changed(|after| {
            after["inventory"]["services"][0]["entry"]["backends"][0]["host_port"] = 8081.into();
        }));
        assert_erased(&changed(|after| {
            after["inventory"]["services"][0]["entry"]["backends"][0]["node_ip"] =
                "10.213.238.3".into();
        }));
    }

    #[test]
    fn only_a_backends_health_is_left_out() {
        // A `healthy` anywhere else isn't a backend's health check result.
        assert_erased(&changed(|after| {
            after["inventory"]["healthy"] = true.into();
        }));
        assert_erased(&changed(|after| {
            after["schema"] = 5.into();
        }));
    }
}
