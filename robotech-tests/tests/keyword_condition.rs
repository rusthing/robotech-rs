//! `build_like_condition` 的 SQL 口径：多关键字 AND、单关键字跨列 OR、显式 `ESCAPE '!'`。
//!
//! 只构造 SQL 字符串，不需要真实数据库。

use robotech::dao::build_like_condition;
use robotech_tests::mo::tx_item::{Column, Entity};
use sea_orm::{ColumnTrait, Condition, DbBackend, EntityTrait, QueryFilter, QueryTrait};

fn build_sql(keyword: &str) -> String {
    Entity::find()
        .filter(build_like_condition(keyword, &[Column::Code, Column::Name]))
        .build(DbBackend::Postgres)
        .to_string()
}

#[test]
fn single_keyword_is_or_across_columns_with_escape() {
    let sql = build_sql("a_b");
    assert!(sql.contains(r#"LOWER("code") LIKE '%a!_b%' ESCAPE '!'"#), "{sql}");
    assert!(sql.contains(r#"LOWER("name") LIKE '%a!_b%' ESCAPE '!'"#), "{sql}");
    assert!(sql.contains(" OR "), "{sql}");
    assert!(!sql.contains(" AND "), "{sql}");
}

#[test]
fn multiple_keywords_are_anded_and_each_is_or_across_columns() {
    let sql = build_sql("张三 138");
    assert!(sql.contains(" LIKE '%张三%' ESCAPE '!'"), "{sql}");
    assert!(sql.contains(" LIKE '%138%' ESCAPE '!'"), "{sql}");
    // 两个关键字之间是 AND，每个关键字内部是跨列 OR
    assert!(sql.contains(") AND ("), "{sql}");
    assert_eq!(sql.matches(" LIKE ").count(), 4, "{sql}");
}

#[test]
fn wildcard_characters_are_literal_and_quotes_keep_phrase() {
    let sql = build_sql("100% \"a b\"");
    assert!(sql.contains(r#"LIKE '%100!%%' ESCAPE '!'"#), "{sql}");
    assert!(sql.contains(r#"LIKE '%a b%' ESCAPE '!'"#), "{sql}");
    assert_eq!(sql.matches(" LIKE ").count(), 4, "{sql}");
}

#[test]
fn blank_keyword_adds_no_condition() {
    let sql = build_sql("   ");
    assert!(!sql.contains("LIKE"), "{sql}");
}

#[test]
fn blank_keyword_nested_with_other_conditions_is_ignored() {
    let sql = Entity::find()
        .filter(
            Condition::all()
                .add(Column::Code.eq("x"))
                .add(build_like_condition("   ", &[Column::Code, Column::Name])),
        )
        .build(DbBackend::Postgres)
        .to_string();
    assert!(sql.contains(r#""code" = 'x'"#), "{sql}");
    assert!(!sql.contains("()"), "空关键字不能留下空括号条件: {sql}");
    assert!(!sql.contains("LIKE"), "{sql}");
}

#[test]
fn multiple_keywords_combine_with_extra_condition() {
    let sql = Entity::find()
        .filter(
            Condition::all()
                .add(Column::Code.eq("x"))
                .add(build_like_condition("a b", &[Column::Code, Column::Name])),
        )
        .build(DbBackend::Postgres)
        .to_string();
    assert!(sql.contains(r#""code" = 'x'"#), "{sql}");
    assert_eq!(sql.matches(" LIKE ").count(), 4, "{sql}");
    assert!(sql.contains(") AND ("), "{sql}");
}
