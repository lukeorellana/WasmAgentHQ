use std::io::Write;
use wasmagenthq_control_plane::azure_identity::{
    cognitive_services_token_form, read_federated_token,
};

#[test]
fn workload_identity_uses_cognitive_scope_and_bounded_projected_token() {
    let body = cognitive_services_token_form(
        "11111111-1111-4111-8111-111111111111",
        "header.payload.signature",
    );
    assert!(body.contains("client_id=11111111-1111-4111-8111-111111111111"));
    assert!(body.contains("scope=https%3A%2F%2Fcognitiveservices.azure.com%2F.default"));
    assert!(body.contains("client_assertion=header.payload.signature"));
    assert!(body.contains("grant_type=client_credentials"));
    assert!(!body.contains("account_key"));

    let path = std::env::temp_dir().join(format!("wahq-wi-{}.jwt", uuid::Uuid::new_v4()));
    std::fs::write(&path, " projected-token\n").unwrap();
    assert_eq!(read_federated_token(&path).unwrap(), "projected-token");

    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(&vec![b'x'; 16_385]).unwrap();
    drop(file);
    let error = read_federated_token(&path).unwrap_err();
    assert!(error.to_string().contains("bounded"));
    std::fs::remove_file(path).unwrap();
}
