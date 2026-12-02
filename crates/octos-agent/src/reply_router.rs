// Not compiled: positive case for scripts/ci-budget-check.py rules 8 and 9.
pub struct ReplyRouter {
    pub guardian_name: String,
    pub confirmed: bool,
}

pub fn route(router: &ReplyRouter, manifest_path: &str) -> bool {
    router.confirmed && !manifest_path.is_empty()
}
