use pipi::{settings, wizard::DBOption};
use rstest::rstest;

use super::*;
use crate::assertion;

pub fn run_generator(db: DBOption) -> TestGenerator {
    let settings = settings::Settings {
        package_name: "pipi-app-test".to_string(),
        module_name: "pipi_app_test".to_string(),
        db: db.into(),
        ..Default::default()
    };

    TestGenerator::generate(settings)
}

#[rstest]
fn test_config_file_no_db(
    #[values("config/development.yaml", "config/test.yaml")] config_file: &str,
) {
    let generator = run_generator(DBOption::None);
    let content = assertion::yaml::load(generator.path(config_file));
    assertion::yaml::assert_path_is_empty(&content, &["database"]);
}

#[rstest]
fn test_config_with_sqlite(
    #[values(DBOption::Sqlite, DBOption::Postgres)] db: DBOption,
    #[values("config/development.yaml", "config/test.yaml")] config_file: &str,
) {
    let generator = run_generator(db.clone());
    let content = assertion::yaml::load(generator.path(config_file));

    insta::assert_snapshot!(
        format!(
            "{}_config_database_{:?}",
            config_file.replace(['/', '.'], "_"),
            db
        ),
        format!(
            "{:#?}",
            assertion::yaml::get_value_at_path(&content, &["database"]).unwrap()
        )
    );
}

#[rstest]
fn test_cargo_toml(#[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption) {
    let generator = run_generator(db.clone());
    let content = assertion::toml::load(generator.path("Cargo.toml"));

    insta::assert_snapshot!(
        format!("cargo_dependencies_{:?}", db),
        content.get("dependencies").unwrap()
    );
}

#[rstest]
fn test_app_rs(#[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption) {
    let generator = run_generator(db.clone());
    insta::assert_snapshot!(
        format!("src_app_rs_{:?}", db),
        std::fs::read_to_string(generator.path("src/app.rs")).expect("could not open file")
    );
}

#[rstest]
fn test_src_lib_rs(#[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption) {
    let generator = run_generator(db.clone());

    let content =
        std::fs::read_to_string(generator.path("src/lib.rs")).expect("could not open file");

    if db.enable() {
        assertion::string::assert_line_regex(&content, "(?m)^pub mod models;$");
    } else {
        assertion::string::assert_str_not_exists(&content, "pub mod models;");
    }
}

#[rstest]
fn test_src_bin_main_rs(
    #[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption,
) {
    let generator = run_generator(db.clone());

    let content =
        std::fs::read_to_string(generator.path("src/bin/main.rs")).expect("could not open file");

    if db.enable() {
        assertion::string::assert_line_regex(&content, "(?m)^use migration::Migrator;$");
        assertion::string::assert_line_regex(
            &content,
            r"(?m)^    cli::main::<App, Migrator>\(\).await$",
        );
    } else {
        assertion::string::assert_str_not_exists(&content, "(?m)^use migration::Migrator;$");
        assertion::string::assert_line_regex(&content, r"(?m)^    cli::main::<App>\(\).await");
    }
}

#[rstest]
#[cfg(windows)]
fn test_src_bin_tool_rs(
    #[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption,
) {
    let generator = run_generator(db.clone());

    let content =
        std::fs::read_to_string(generator.path("src/bin/tool.rs")).expect("could not open file");

    if db.enable() {
        assertion::string::assert_line_regex(&content, "(?m)^use migration::Migrator;$");
        assertion::string::assert_line_regex(
            &content,
            r"(?m)^    cli::main::<App, Migrator>\(\).await$",
        );
    } else {
        assertion::string::assert_str_not_exists(&content, "(?m)^use migration::Migrator;$");
        assertion::string::assert_line_regex(&content, r"(?m)^    cli::main::<App>\(\).await");
    }
}

#[rstest]
fn test_tests_mod_rs(#[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption) {
    let generator = run_generator(db.clone());

    let content =
        std::fs::read_to_string(generator.path("tests/mod.rs")).expect("could not open file");

    if db.enable() {
        assertion::string::assert_line_regex(&content, "(?m)^mod models;$");
    } else {
        assertion::string::assert_str_not_exists(&content, "mod models;");
    }
}

#[rstest]
fn test_production_config_generated(
    #[values(DBOption::None, DBOption::Sqlite, DBOption::Postgres)] db: DBOption,
) {
    let generator = run_generator(db.clone());
    let prod_path = generator.path("config/production.yaml");
    let raw = std::fs::read_to_string(&prod_path).expect("could not open production.yaml");
    assert!(!raw.trim().is_empty(), "production.yaml must not be empty");
    let content = assertion::yaml::load(prod_path);
    assertion::yaml::assert_path_value_eq_string(&content, &["logger", "format"], "json");
    if db.enable() {
        assertion::yaml::assert_path_value_eq_bool(&content, &["database", "auto_migrate"], false);
    } else {
        assertion::yaml::assert_path_is_empty(&content, &["database"]);
    }
}
