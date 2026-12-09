use super::Lookup;
use crate::posting::Term;
use crate::primary::Fields;
use crate::select::parse;

fn fields(pairs: &[(&str, &str)]) -> Fields {
    Fields::from_pairs(pairs.iter().map(|(field, value)| ((*field).to_owned(), (*value).to_owned()))).unwrap()
}

#[test]
fn parser_accepts_prefix_and_round_trips_display() {
    let expression = parse("(prefix tag sensor-)").unwrap();
    assert_eq!(expression.to_string(), "(prefix \"tag\" \"sensor-\")");
    let quoted = parse(r#"(prefix tag "sensor a/")"#).unwrap();
    assert_eq!(quoted.to_string(), r#"(prefix "tag" "sensor a/")"#);
}

#[test]
fn prefix_matches_on_utf8_bytes_including_multibyte_values() {
    let data = fields(&[
        ("tag", "sensor-1"),
        ("tag", "sensor-22"),
        ("tag", "switch-1"),
        ("name", "传感器A"),
        ("name", "传感设备B"),
        ("name", "探测器C"),
    ]);

    assert!(parse("(prefix tag sensor-)").unwrap().matches(&data));
    assert!(!parse("(prefix tag sensor-11)").unwrap().matches(&data));
    assert!(!parse("(prefix tag SENSOR)").unwrap().matches(&data));
    let chinese = parse("(prefix name 传感)").unwrap();
    assert!(chinese.matches(&data));
    let probe = parse("(prefix name 探测)").unwrap();
    assert!(probe.matches(&fields(&[("name", "探测器C")])));
    assert!(!probe.matches(&fields(&[("name", "传感器A")])));

    // An empty prefix matches every value of the named field.
    assert!(parse("(prefix tag \"\")").unwrap().matches(&data));
    assert!(!parse("(prefix missing \"\")").unwrap().matches(&data));
}

#[test]
fn lookups_distinguish_exact_and_prefix_and_deduplicate_repeats() {
    let expression = parse(
        "(and (or (prefix tag sensor-) (eq color red)) (or (prefix tag sensor-) (eq color red)))",
    )
    .unwrap();
    let lookups = expression.lookups("lab").unwrap();
    assert_eq!(lookups.len(), 2);
    let exact = Lookup::Exact(Term::new("lab", "color", "red").unwrap());
    let prefix = Lookup::Prefix(Term::new("lab", "tag", "sensor-").unwrap());
    assert!(lookups.contains(&exact));
    assert!(lookups.contains(&prefix));
    assert!(prefix.is_prefix());
    assert!(!exact.is_prefix());
}

#[test]
fn boolean_expressions_compose_prefix_leaves() {
    let expression = parse(
        "(and (prefix tag sensor-) (or (eq area west) (eq area east)))",
    )
    .unwrap();
    assert!(expression.matches(&fields(&[("tag", "sensor-9"), ("area", "west")])));
    assert!(!expression.matches(&fields(&[("tag", "switch-9"), ("area", "west")])));
    assert!(!expression.matches(&fields(&[("tag", "sensor-9"), ("area", "north")])));
}

#[test]
fn prefix_validates_like_equality_terms() {
    assert!(parse("(prefix tag \"bad\u{1}value\")").is_err());
    assert!(parse("(prefix)").is_err());
    assert!(parse("(prefix tag)").is_err());
    assert!(parse("(prefix tag a b)").is_err());
}
