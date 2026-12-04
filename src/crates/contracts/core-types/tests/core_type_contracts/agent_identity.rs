use openbitfun_core_types::agent_identity::{
    canonical_agent_config_id, canonical_agent_id, HarnessId,
};

#[test]
fn legacy_harness_ids_read_as_canonical_and_write_only_canonical_ids() {
    for (legacy, canonical) in [
        ("minimal", "Minimal"),
        ("balanced", "Standard"),
        ("agentic", "Standard"),
        ("Agentic", "Standard"),
        ("Ultra", "Ultimate"),
        ("ultimate", "Ultimate"),
        ("creative", "Creative"),
    ] {
        let parsed: HarnessId = serde_json::from_value(serde_json::json!(legacy)).unwrap();
        assert_eq!(parsed.as_str(), canonical);
        assert_eq!(serde_json::to_value(parsed).unwrap(), canonical);
        assert_eq!(
            HarnessId::from_legacy_id(parsed.legacy_wire_id()),
            Some(parsed)
        );
    }
}

#[test]
fn unknown_and_source_qualified_agent_identity_survives_normalization() {
    for id in [
        "Claw",
        "DeepResearch",
        "custom::agentic",
        "external::Ultra",
        "FutureHarness",
    ] {
        assert_eq!(canonical_agent_id(id), id);
    }
    assert_eq!(canonical_agent_config_id("coding_shared"), "Standard");
    assert_eq!(canonical_agent_id("coding_shared"), "coding_shared");
}

#[test]
fn published_harness_ids_match_the_product_contract() {
    let contract: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../shared/agent-harness/contract.json"
    ))
    .unwrap();
    let harnesses = contract["harnesses"].as_array().unwrap();
    assert_eq!(HarnessId::ALL.len(), harnesses.len());
    for entry in harnesses {
        let id = entry["id"].as_str().unwrap();
        let parsed: HarnessId = serde_json::from_value(entry["id"].clone()).unwrap();
        assert_eq!(parsed.as_str(), id);
        assert_eq!(
            parsed.legacy_wire_id(),
            entry["legacyWireId"].as_str().unwrap()
        );
        for alias in entry["legacyIds"].as_array().unwrap() {
            assert_eq!(
                HarnessId::from_legacy_id(alias.as_str().unwrap()),
                Some(parsed)
            );
            assert_eq!(
                serde_json::from_value::<HarnessId>(alias.clone()).unwrap(),
                parsed
            );
        }
        if let Some(aliases) = entry["legacyConfigIds"].as_array() {
            for alias in aliases {
                assert_eq!(canonical_agent_config_id(alias.as_str().unwrap()), id);
            }
        }
    }
}
