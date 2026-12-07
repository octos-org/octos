use std::io::Read;

pub(crate) fn read_tool_input() -> (String, String) {
    let tool = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "unknown".to_owned());
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        fail(&format!("Failed to read stdin: {error}"));
    }
    (tool, input)
}

pub(crate) fn fail(message: &str) -> ! {
    println!(
        "{}",
        serde_json::json!({"output": message, "success": false})
    );
    std::process::exit(1);
}
