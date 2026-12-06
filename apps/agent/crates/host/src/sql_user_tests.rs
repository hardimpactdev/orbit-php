use super::*;

#[test]
fn existing_roles_need_a_row_or_the_exact_attempt_tag() {
    let mut input: UserInput = serde_json::from_value(json!({
        "run":{"id":"id","started_at":"start","container_port":5432,"host":"127.0.0.1","port":5432,"user":"postgres"},
        "driver":"pgsql","database":"test","owner":"owner","username":"reader",
        "attempt":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","adopt":false,
        "grants":{"read_only":true,"replication":false,"recorded_replication":false},
    }))
    .unwrap();

    assert!(check_role(
        &input,
        Some(&input.attempt),
        RoleAccess {
            plain: true,
            open: false
        }
    )
    .is_ok());
    assert!(check_role(
        &input,
        Some("another-attempt"),
        RoleAccess {
            plain: true,
            open: true
        }
    )
    .is_err());
    assert!(check_role(
        &input,
        None,
        RoleAccess {
            plain: true,
            open: true
        }
    )
    .is_err());

    input.adopt = true;
    assert!(check_role(
        &input,
        None,
        RoleAccess {
            plain: true,
            open: true
        }
    )
    .is_ok());
    assert!(check_role(
        &input,
        Some(&input.attempt),
        RoleAccess {
            plain: false,
            open: true
        }
    )
    .is_err());
}
