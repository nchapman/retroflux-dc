use serde_json::{Value, json};

#[test]
fn driving_pilot_assigns_every_maple_port_and_can_control_the_taxi() {
    let plan: Value = serde_json::from_str(include_str!("../suites/gameplay/presets/ntsc.json"))
        .expect("valid NTSC preset");
    let pilot = &plan["cases"][0];
    assert_eq!(
        pilot["reference_controllers"],
        json!(["1=1", "2=0", "3=0", "4=0"]),
        "Flycast discovers the VMU on the fourth assignment"
    );
    assert_eq!(
        pilot["candidate_controllers"], pilot["reference_controllers"],
        "offline self-comparison uses the candidate layout for the second Flycast instance"
    );
    let choices = pilot["choices"].as_array().unwrap();
    assert!(choices.len() <= 8, "Lab allows at most eight choices");
    for action in [
        "idle",
        "start",
        "b",
        "a+r2",
        "r2",
        "lx=-20000+r2",
        "lx=20000+r2",
    ] {
        assert!(choices.iter().any(|v| v == action), "missing {action}");
    }
}
