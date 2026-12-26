pub fn ready<'a>(mut conditions: impl Iterator<Item = (&'a str, &'a str)>, deleting: bool) -> bool {
    !deleting && conditions.any(|(name, status)| name == "Ready" && status == "True")
}
