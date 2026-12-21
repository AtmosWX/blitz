//! A password input shows a mask, and its value reaches the page all the same.

use blitz_dom::{QualName, local_name, ns};
use blitz_test_harness::Harness;
use blitz_traits::events::UiEvent;

fn text(harness: &Harness, node: blitz_traits::node_id::NodeId) -> (String, String) {
    let document = harness.base();
    let input = document
        .get_node(node)
        .unwrap()
        .element_data()
        .unwrap()
        .text_input_data()
        .unwrap();
    (
        input.value().to_string(),
        input.editor.raw_text().to_string(),
    )
}

#[test]
fn a_password_input_is_masked_until_its_type_changes() {
    let mut harness = Harness::from_html(
        r#"<html><body><input type="password" value="hi" autofocus></body></html>"#,
    );
    let input = harness.focused().unwrap();
    assert_eq!(text(&harness, input), ("hi".into(), "••".into()));

    let _ = harness.dispatch_recorded([UiEvent::Paste("é".into())]);
    let (value, shown) = text(&harness, input);
    assert_eq!(value.chars().count(), 3);
    assert!(value.contains('é'));
    assert_eq!(shown, "•••");

    let kind = || QualName::new(None, ns!(), local_name!("type"));
    harness
        .base_mut()
        .mutate()
        .set_attribute(input, kind(), "text");
    assert_eq!(text(&harness, input), (value.clone(), value.clone()));
    harness
        .base_mut()
        .mutate()
        .set_attribute(input, kind(), "password");
    assert_eq!(text(&harness, input), (value.clone(), "•••".into()));
    harness.base_mut().mutate().clear_attribute(input, kind());
    assert_eq!(text(&harness, input), (value.clone(), value));
}
