//! # `search_values` 列去重值查询语义
//!
//! 验证 `#[dao]` / `#[svc]` 生成的 `search_values`（列筛选「数据库值筛选」取数）：
//!
//! | 场景 | 断言点 |
//! |---|---|
//! | 白名单 | DTO 标 `@values` 的字段可查；未标字段（`code`）直接参数校验错误 |
//! | 去重排序 | 只返回去重值、按值升序；空串不进值列表且 `has_empty=true` |
//! | 值搜索 | `_value` 关键字包含匹配、忽略大小写 |
//! | 计数 | `with_count=true` 按命中行数降序并对同值计数 |
//! | 截断 | `limit` 小于去重值数时 `truncated=true` 且最多返回 `limit` 条 |
//! | 数据范围 | 注册策略后，值列表与 `has_empty` 同源排除范围外数据 |
//!
//! 用真实 PostgreSQL 在独立 schema 建表跑。
//!
//! ## 怎么跑
//!
//! ```text
//! ROBOTECH_TEST_DB_URL='postgres://postgres:postgres@127.0.0.1:5432/postgres' \
//!   cargo test -p robotech-tests --test column_values
//! ```
//!
//! 没设环境变量时测试**跳过**并打印提示。

use idworker::IdWorkerConfig;
use robotech::api::U64;
use robotech::dao::{set_data_scope, DataScope, SearchParams};
use robotech::db::{setup_db_conn, DbConnConfig};
use robotech::svc::SvcError;
use robotech_tests::dto::tx_item_dto::TxItemAddDto;
use robotech_tests::mo::tx_item::Column;
use robotech_tests::svc::TxItemSvc;
use sea_orm::{ColumnTrait, Condition, ConnectionTrait, Database, DatabaseConnection};

const SCHEMA: &str = "robotech_column_values_test";

/// 只放行 `ticket-` 前缀的编码；表名即实体模块名 `tx_item`
struct TicketScope;

impl DataScope for TicketScope {
    fn condition(&self, table: &str) -> Option<Condition> {
        if table == "tx_item" {
            Some(Condition::all().add(Column::Code.starts_with("ticket-")))
        } else {
            None
        }
    }
}

async fn 准备环境(url: &str) {
    let admin = Database::connect(url).await.expect("连接测试数据库失败");
    admin
        .execute_unprepared(&format!("drop schema if exists {SCHEMA} cascade"))
        .await
        .expect("删除测试 schema 失败");
    admin
        .execute_unprepared(&format!("create schema {SCHEMA}"))
        .await
        .expect("创建测试 schema 失败");
    admin
        .execute_unprepared(&format!(
            r#"
            create table {SCHEMA}.tx_item (
               id         int8        not null,
               code       varchar(50) not null,
               name       varchar(50) null,
               creater_id int8        not null,
               create_ms  int8        not null,
               updater_id int8        not null,
               update_ms  int8        not null,
               constraint pk_tx_item primary key (id),
               constraint ak_code_tx_item unique (code)
            );
            create table {SCHEMA}.tx_marker (
               note varchar(200) not null,
               constraint pk_tx_marker primary key (note)
            );
            "#
        ))
        .await
        .expect("建表失败");

    let cfg: DbConnConfig = serde_json::from_str(&format!(
        r#"{{"url": "{url}", "max-connections": 5, "schema-search-path": "{SCHEMA}"}}"#
    ))
    .expect("构造数据库配置失败");
    setup_db_conn(cfg, &None)
        .await
        .expect("初始化框架连接池失败");
    idworker::setup_id_worker(IdWorkerConfig::default(), &None).expect("初始化 idworker 失败");
}

/// 插入一行，审计字段沿用框架兜底
async fn 建行(code: &str, name: Option<&str>) {
    let mut dto = TxItemAddDto::default();
    dto.code = Some(code.to_string());
    dto.name = Some(name.map(|v| v.to_string()));
    dto._current_user_id = U64::from(1u64);
    TxItemSvc::add(dto, None::<&DatabaseConnection>)
        .await
        .unwrap_or_else(|e| panic!("建行 {code} 失败：{e}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 列值查询口径() {
    let Ok(url) = std::env::var("ROBOTECH_TEST_DB_URL") else {
        eprintln!(
            "跳过：未设置 ROBOTECH_TEST_DB_URL；\
             需要真实 PostgreSQL，例如 postgres://postgres:postgres@127.0.0.1:5432/postgres"
        );
        return;
    };
    准备环境(&url).await;

    建行("ticket-001", Some("alpha")).await;
    建行("ticket-002", Some("alpha")).await;
    建行("ticket-003", Some("beta")).await;
    建行("ticket-004", Some("")).await;
    建行("other-001", Some("gamma")).await;
    建行("other-002", None).await;

    // 1. 白名单：未标 @values 的字段直接拒绝（参数校验错误）
    let err = TxItemSvc::search_values(
        SearchParams::default(),
        "code",
        None,
        50,
        false,
        None::<&DatabaseConnection>,
    )
    .await
    .expect_err("未标 @values 的字段必须被拒绝");
    assert!(
        matches!(err, SvcError::Validation(_)),
        "白名单外字段应返回参数校验错误，实际：{err:?}"
    );

    // 2. 数据范围：只统计 ticket- 行（two alpha + one beta + one empty），注册后全程生效
    if let Err(existing) = set_data_scope(TicketScope) {
        panic!(
            "数据范围只能注册一次，已有策略：{}",
            std::any::type_name_of_val(&*existing)
        );
    }

    let ro = TxItemSvc::search_values(
        SearchParams::default(),
        "name",
        None,
        50,
        false,
        None::<&DatabaseConnection>,
    )
    .await
    .expect("查询去重值失败");
    let values = ro.extra.expect("缺少 extra");
    assert_eq!(values.field, "name");
    assert_eq!(
        values
            .values
            .iter()
            .map(|v| v.value.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"],
        "值列表应去重升序，空串不进列表，范围外 gamma 不出现"
    );
    assert!(values.values.iter().all(|v| v.count.is_none()));
    assert!(values.has_empty, "ticket-004 的空串应让 has_empty=true");
    assert!(!values.truncated);

    // 3. 值搜索：包含匹配、忽略大小写，且仍受数据范围约束
    let ro = TxItemSvc::search_values(
        SearchParams::default(),
        "name",
        Some("ALP"),
        50,
        false,
        None::<&DatabaseConnection>,
    )
    .await
    .expect("值关键字查询失败");
    assert_eq!(
        ro.extra
            .expect("缺少 extra")
            .values
            .iter()
            .map(|v| v.value.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha"]
    );

    // 4. 计数：alpha=2、beta=1，按行数降序
    let ro = TxItemSvc::search_values(
        SearchParams::default(),
        "name",
        None,
        50,
        true,
        None::<&DatabaseConnection>,
    )
    .await
    .expect("带计数查询失败");
    let values = ro.extra.expect("缺少 extra");
    assert_eq!(
        values
            .values
            .iter()
            .map(|v| (v.value.as_str(), v.count))
            .collect::<Vec<_>>(),
        vec![("alpha", Some(2)), ("beta", Some(1))]
    );

    // 5. 截断：limit=1 时只返回 1 条且 truncated=true
    let ro = TxItemSvc::search_values(
        SearchParams::default(),
        "name",
        None,
        1,
        false,
        None::<&DatabaseConnection>,
    )
    .await
    .expect("带上限查询失败");
    let values = ro.extra.expect("缺少 extra");
    assert_eq!(values.values.len(), 1);
    assert!(values.truncated);

    // 6. 不存在的字段：白名单校验先拦截
    let err = TxItemSvc::search_values(
        SearchParams::default(),
        "no_such_column",
        None,
        50,
        false,
        None::<&DatabaseConnection>,
    )
    .await
    .expect_err("不存在的字段应被拒绝");
    assert!(matches!(err, SvcError::Validation(_)));
}
