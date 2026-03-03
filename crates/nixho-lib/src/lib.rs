pub fn greeting() -> String {
    "Hello from nixho!".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeting_contains_nixho() {
        let msg = greeting();
        assert!(msg.contains("nixho"), "greeting should mention nixho");
    }

    #[test]
    fn greeting_is_not_empty() {
        assert!(!greeting().is_empty());
    }
}
