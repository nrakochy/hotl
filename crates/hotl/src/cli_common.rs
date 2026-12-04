pub(crate) fn report(command: &str, result: Result<String, String>) -> i32 {
    report_text(command, result.map(|msg| msg + "\n"))
}

pub(crate) fn report_text(command: &str, result: Result<String, String>) -> i32 {
    match result {
        Ok(msg) => {
            print!("{msg}");
            0
        }
        Err(e) => {
            eprintln!("hotl {command}: {e}");
            1
        }
    }
}

pub(crate) fn usage(text: &str) -> i32 {
    eprintln!("{text}");
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_and_the_usage_line_map_to_the_exit_codes() {
        assert_eq!(report("skills", Ok("done".into())), 0);
        assert_eq!(report("skills", Err("no".into())), 1);
        assert_eq!(report_text("workflows", Ok("done\n".into())), 0);
        assert_eq!(report_text("workflows", Err("no".into())), 1);
        assert_eq!(usage("usage: hotl skills"), 2);
    }
}
