//! The tests of the reading of a key file.

use serde_json::json;

use super::*;

fn manifest(flags: &Value) -> String {
    json!({ "flags": flags }).to_string()
}

fn one_key(key: &Value) -> Result<Catalogue, CatalogueError> {
    Catalogue::parse(&manifest(&json!({ "orders.example": key })))
}

fn boolean_key() -> Value {
    json!({
        "flagType": "boolean",
        "defaultValue": true,
        "description": "Off: nothing is written.",
        "owner": "apps/api"
    })
}

#[test]
fn a_file_in_the_format_of_the_standard_is_read() {
    let catalogue = Catalogue::parse(
        &json!({
            "$schema": "https://raw.githubusercontent.com/open-feature/cli/main/schema/v0/flag-manifest.json",
            "flags": {
                "api.accept-writes": boolean_key(),
                "orders.page-size": {
                    "flagType": "integer",
                    "defaultValue": 50,
                    "description": "Orders on one page.",
                    "owner": "services/orders",
                    "minimum": 1,
                    "maximum": 500,
                    "removeWith": "#412"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    assert_eq!(catalogue.len(), 2);
    let writes = catalogue.get("api.accept-writes").unwrap();
    assert_eq!(writes.flag_type(), FlagType::Boolean);
    assert_eq!(writes.default(), &FlagValue::Boolean(true));
    assert_eq!(writes.owner(), "apps/api");
    assert_eq!(writes.method_name(), "api_accept_writes");
    assert_eq!(writes.remove_with(), None);
    let page = catalogue.get("orders.page-size").unwrap();
    assert_eq!(
        page.limits(),
        &Limits::Integer {
            minimum: Some(1),
            maximum: Some(500)
        }
    );
    assert_eq!(page.remove_with(), Some("#412"));
    assert_eq!(
        catalogue
            .keys()
            .map(KeyDefinition::name)
            .collect::<Vec<_>>(),
        ["api.accept-writes", "orders.page-size"]
    );
}

#[test]
fn a_file_without_keys_is_a_catalogue_without_keys() {
    assert!(Catalogue::parse(r#"{"flags": {}}"#).unwrap().is_empty());
}

#[test]
fn a_key_that_stands_twice_is_refused() {
    let twice = r#"{"flags": {
        "api.accept-writes": {"flagType": "boolean", "defaultValue": true, "description": "a", "owner": "b"},
        "api.accept-writes": {"flagType": "boolean", "defaultValue": false, "description": "a", "owner": "b"}
    }}"#;
    let error = Catalogue::parse(twice).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the key `api.accept-writes` stands twice"),
        "{error}"
    );
}

#[test]
fn an_unknown_field_is_refused_and_named() {
    let mut key = boolean_key();
    key["defualtValue"] = json!(false);
    let error = one_key(&key).unwrap_err();
    assert!(error.to_string().contains("defualtValue"), "{error}");

    let error = Catalogue::parse(r#"{"flags": {}, "keys": {}}"#).unwrap_err();
    assert!(error.to_string().contains("`keys`"), "{error}");
}

#[test]
fn a_name_that_cannot_become_a_method_is_refused() {
    for name in [
        "writes",
        "Api.writes",
        "api..writes",
        "api.accept_writes",
        "api.-writes",
        "api.writes-",
        "api.1writes",
        "api.accept--writes",
        ".api.writes",
        "api writes.on",
    ] {
        let error = Catalogue::parse(&manifest(&json!({ name: boolean_key() }))).unwrap_err();
        assert_eq!(
            error,
            CatalogueError::KeyName {
                key: name.to_owned()
            },
            "{name}"
        );
    }
    let long = format!("api.{}", "a".repeat(KEY_MAX_LENGTH));
    assert!(matches!(
        Catalogue::parse(&manifest(&json!({ long: boolean_key() }))),
        Err(CatalogueError::KeyName { .. })
    ));
}

#[test]
fn two_keys_that_would_share_a_method_are_refused() {
    let error = Catalogue::parse(&manifest(&json!({
        "api.accept-writes": boolean_key(),
        "api.accept.writes": boolean_key()
    })))
    .unwrap_err();
    assert_eq!(
        error,
        CatalogueError::SameMethod {
            first: "api.accept-writes".to_owned(),
            second: "api.accept.writes".to_owned(),
            method: "api_accept_writes".to_owned()
        }
    );
}

#[test]
fn the_type_object_and_an_unknown_type_are_refused() {
    let mut key = boolean_key();
    key["flagType"] = json!("object");
    key["defaultValue"] = json!({});
    assert_eq!(
        one_key(&key).unwrap_err(),
        CatalogueError::ObjectType {
            key: "orders.example".to_owned()
        }
    );

    key["flagType"] = json!("number");
    assert_eq!(
        one_key(&key).unwrap_err(),
        CatalogueError::UnknownType {
            key: "orders.example".to_owned(),
            given: "number".to_owned()
        }
    );
}

#[test]
fn a_key_without_description_or_owner_is_refused() {
    for field in ["description", "owner"] {
        let mut key = boolean_key();
        key[field] = json!("  ");
        assert_eq!(
            one_key(&key).unwrap_err(),
            CatalogueError::Missing {
                key: "orders.example".to_owned(),
                field
            }
        );
        key.as_object_mut().unwrap().remove(field);
        assert!(matches!(one_key(&key), Err(CatalogueError::Missing { .. })));
    }
}

#[test]
fn a_default_of_another_type_is_refused_with_a_clear_text() {
    let mut key = boolean_key();
    key["defaultValue"] = json!("yes");
    let error = one_key(&key).unwrap_err();
    assert_eq!(
        error.to_string(),
        "the default of the key `orders.example` must be of the type boolean, and `\"yes\"` is not"
    );

    let error = one_key(&json!({
        "flagType": "integer", "defaultValue": 1.5, "description": "a", "owner": "b"
    }))
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the default of the key `orders.example` must be of the type integer, and `1.5` is not"
    );
}

#[test]
fn a_default_outside_the_limits_is_refused_with_a_clear_text() {
    let error = one_key(&json!({
        "flagType": "integer", "defaultValue": 0, "description": "a", "owner": "b",
        "minimum": 1, "maximum": 500
    }))
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the default `0` of the key `orders.example` is outside its limits: it takes a whole number from 1 to 500"
    );

    let error = one_key(&json!({
        "flagType": "string", "defaultValue": "later", "description": "a", "owner": "b",
        "allowedValues": ["manual", "auto"]
    }))
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the default `later` of the key `orders.example` is outside its limits: it takes one of manual, auto"
    );
}

#[test]
fn limits_that_do_not_fit_the_type_are_refused() {
    let cases = [
        (
            json!({"flagType": "boolean", "defaultValue": true, "minimum": 0}),
            "a boolean has no limits",
        ),
        (
            json!({"flagType": "integer", "defaultValue": 1, "allowedValues": ["a"]}),
            "`allowedValues` belongs to a string",
        ),
        (
            json!({"flagType": "integer", "defaultValue": 1, "minimum": 0.5}),
            "`minimum` must be a whole number",
        ),
        (
            json!({"flagType": "integer", "defaultValue": 1, "minimum": 5, "maximum": 1}),
            "`minimum` is above `maximum`",
        ),
        (
            json!({"flagType": "float", "defaultValue": 1, "maximum": "high"}),
            "`maximum` must be a number",
        ),
        (
            json!({"flagType": "float", "defaultValue": 1, "minimum": 2, "maximum": 1}),
            "`minimum` is above `maximum`",
        ),
        (
            json!({"flagType": "string", "defaultValue": "a", "minimum": 1, "allowedValues": ["a"]}),
            "belong to a number",
        ),
        (
            json!({"flagType": "string", "defaultValue": "a"}),
            "a string lists its `allowedValues`",
        ),
        (
            json!({"flagType": "string", "defaultValue": "a", "allowedValues": []}),
            "a string lists its `allowedValues`",
        ),
        (
            json!({"flagType": "string", "defaultValue": "a", "allowedValues": ["a", "Auto"]}),
            "the value `Auto` cannot be named in code",
        ),
        (
            json!({"flagType": "string", "defaultValue": "a", "allowedValues": ["a", "self"]}),
            "the value `self` cannot be named in code",
        ),
        (
            json!({"flagType": "string", "defaultValue": "a", "allowedValues": ["a", "a"]}),
            "the value `a` stands twice",
        ),
    ];
    for (mut key, expected) in cases {
        key["description"] = json!("a");
        key["owner"] = json!("b");
        let error = one_key(&key).unwrap_err();
        assert!(
            matches!(error, CatalogueError::Limits { .. }),
            "{key}: {error}"
        );
        assert!(error.to_string().contains(expected), "{key}: {error}");
    }
}

fn all_types() -> Catalogue {
    Catalogue::parse(&manifest(&json!({
        "api.accept-writes": boolean_key(),
        "orders.page-size": {
            "flagType": "integer", "defaultValue": 50, "description": "a", "owner": "b",
            "minimum": 1, "maximum": 500
        },
        "orders.discount-share": {
            "flagType": "float", "defaultValue": 0, "description": "a", "owner": "b",
            "minimum": 0, "maximum": 1
        },
        "orders.confirmation": {
            "flagType": "string", "defaultValue": "manual", "description": "a", "owner": "b",
            "allowedValues": ["manual", "auto"]
        },
        "orders.retries": {
            "flagType": "integer", "defaultValue": 3, "description": "a", "owner": "b"
        }
    })))
    .unwrap()
}

#[test]
fn a_typed_text_is_checked_against_type_and_limits() {
    let catalogue = all_types();
    assert_eq!(
        catalogue.value_from_text("api.accept-writes", "false"),
        Ok(FlagValue::Boolean(false))
    );
    assert_eq!(
        catalogue.value_from_text("orders.page-size", "500"),
        Ok(FlagValue::Integer(500))
    );
    assert_eq!(
        catalogue.value_from_text("orders.discount-share", "0.25"),
        Ok(FlagValue::Float(0.25))
    );
    assert_eq!(
        catalogue.value_from_text("orders.confirmation", "auto"),
        Ok(FlagValue::String("auto".to_owned()))
    );
    assert_eq!(
        catalogue.value_from_text("orders.retries", "-7"),
        Ok(FlagValue::Integer(-7))
    );

    let unknown = catalogue
        .value_from_text("orders.no-such-key", "1")
        .unwrap_err();
    assert_eq!(unknown.code(), "flags.unknown_key");
    assert_eq!(unknown.key(), "orders.no-such-key");
    let wrong = catalogue
        .value_from_text("api.accept-writes", "off")
        .unwrap_err();
    assert_eq!(wrong.code(), "flags.wrong_type");
    assert_eq!(
        wrong.to_string(),
        "the key `api.accept-writes` takes a value of the type boolean, and `off` is none"
    );
    let outside = catalogue
        .value_from_text("orders.page-size", "501")
        .unwrap_err();
    assert_eq!(outside.code(), "flags.outside_limits");
    assert_eq!(
        outside.to_string(),
        "the key `orders.page-size` takes a whole number from 1 to 500, and `501` is outside"
    );
    assert_eq!(
        catalogue
            .value_from_text("orders.confirmation", "later")
            .unwrap_err()
            .code(),
        "flags.outside_limits"
    );
    assert_eq!(
        catalogue
            .value_from_text("orders.discount-share", "1.5")
            .unwrap_err()
            .code(),
        "flags.outside_limits"
    );
}

#[test]
fn a_value_of_the_table_is_checked_the_same_way() {
    let catalogue = all_types();
    assert_eq!(
        catalogue.value_from_json("orders.page-size", &json!(20)),
        Ok(FlagValue::Integer(20))
    );
    assert_eq!(
        catalogue
            .value_from_json("orders.page-size", &json!("20"))
            .unwrap_err()
            .code(),
        "flags.wrong_type"
    );
    assert_eq!(
        catalogue
            .value_from_json("orders.page-size", &json!(0))
            .unwrap_err()
            .code(),
        "flags.outside_limits"
    );
    assert_eq!(
        catalogue
            .value_from_json("orders.gone", &json!(true))
            .unwrap_err()
            .code(),
        "flags.unknown_key"
    );
}

#[test]
fn a_typed_value_of_another_type_or_no_number_is_refused() {
    let catalogue = all_types();
    assert_eq!(
        catalogue
            .check("orders.retries", &FlagValue::Boolean(true))
            .unwrap_err()
            .code(),
        "flags.wrong_type"
    );
    assert_eq!(
        catalogue
            .check("orders.discount-share", &FlagValue::Float(f64::NAN))
            .unwrap_err()
            .code(),
        "flags.wrong_type"
    );
    assert_eq!(
        catalogue.check("orders.retries", &FlagValue::Integer(9)),
        Ok(())
    );
}

#[test]
fn a_text_that_would_leave_its_comment_in_generated_code_is_refused() {
    let cases = [
        ("owner", json!("apps/api\npub fn injected() {}"), "owner"),
        ("owner", json!("apps/api\u{7}"), "owner"),
        ("removeWith", json!("#412\r\n#413"), "removeWith"),
        (
            "description",
            json!("Off: nothing.\n```\nlet x = 1;\n```"),
            "description",
        ),
        (
            "description",
            json!("Off: nothing.\n~~~rust"),
            "description",
        ),
        ("description", json!("Off:\u{0}nothing."), "description"),
    ];
    for (field, text, named) in cases {
        let mut key = boolean_key();
        key[field] = text.clone();
        let error = one_key(&key).unwrap_err();
        assert!(
            matches!(error, CatalogueError::Text { field, .. } if field == named),
            "{text}: {error}"
        );
    }
}

#[test]
fn every_line_of_a_description_is_trimmed_so_none_is_taken_for_a_code_example() {
    let mut key = boolean_key();
    key["description"] = json!("  Off: nothing is written.  \n\n    let indented = 4;\n\tA tab.\n");
    let catalogue = one_key(&key).unwrap();
    assert_eq!(
        catalogue.get("orders.example").unwrap().description(),
        "Off: nothing is written.\n\nlet indented = 4;\nA tab."
    );
}

#[test]
fn three_values_that_all_begin_or_all_end_alike_are_refused() {
    let string_key = |values: &[&str]| {
        one_key(&json!({
            "flagType": "string", "defaultValue": values[0], "description": "a", "owner": "b",
            "allowedValues": values
        }))
    };
    for (values, shared) in [
        (&["auto-confirm", "auto-reject", "auto-hold"][..], "auto"),
        (&["fast-mode", "slow-mode", "safe-mode"][..], "mode"),
        (&["auto", "auto-fast", "auto-slow"][..], "auto"),
    ] {
        let error = string_key(values).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "the limits of the key `orders.example` are wrong: every value begins or ends with `{shared}`: say it once, in the name of the key"
            ),
            "{values:?}"
        );
    }
    // Two values may share a part, and three that share none are fine.
    assert!(string_key(&["auto-confirm", "auto-reject"]).is_ok());
    assert!(string_key(&["manual", "auto", "off"]).is_ok());
    assert!(string_key(&["manual-check", "auto", "off-hours"]).is_ok());
}
