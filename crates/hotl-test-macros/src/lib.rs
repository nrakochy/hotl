pub use hotl_test_attr::test;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    OneThread,
    Workers(usize),
}

pub fn shape(value: Option<&str>) -> Result<Shape, String> {
    let Some(text) = value else {
        return Ok(Shape::OneThread);
    };
    match text.parse::<usize>() {
        Ok(0) => Ok(Shape::OneThread),
        Ok(count) => Ok(Shape::Workers(count)),
        Err(_) => Err(format!(
            "HOTL_TEST_WORKERS must be a whole number, got \"{text}\""
        )),
    }
}

pub fn test_runtime() -> tokio::runtime::Runtime {
    let value = std::env::var_os("HOTL_TEST_WORKERS").map(|v| v.to_string_lossy().into_owned());
    let mut builder = match shape(value.as_deref()).unwrap_or_else(|message| panic!("{message}")) {
        Shape::OneThread => tokio::runtime::Builder::new_current_thread(),
        Shape::Workers(count) => {
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.worker_threads(count);
            builder
        }
    };
    builder
        .enable_all()
        .build()
        .expect("the test runtime could not be built")
}

#[cfg(test)]
mod tests {
    use super::{shape, Shape};

    #[test]
    fn shape_is_one_thread_when_unset_or_zero() {
        assert_eq!(shape(None), Ok(Shape::OneThread));
        assert_eq!(shape(Some("0")), Ok(Shape::OneThread));
    }

    #[test]
    fn shape_reads_a_worker_count() {
        assert_eq!(shape(Some("3")), Ok(Shape::Workers(3)));
        assert_eq!(shape(Some("1")), Ok(Shape::Workers(1)));
    }

    #[test]
    fn shape_refuses_a_word() {
        assert_eq!(
            shape(Some("three")),
            Err("HOTL_TEST_WORKERS must be a whole number, got \"three\"".to_string())
        );
        assert_eq!(
            shape(Some("-1")),
            Err("HOTL_TEST_WORKERS must be a whole number, got \"-1\"".to_string())
        );
    }
}
