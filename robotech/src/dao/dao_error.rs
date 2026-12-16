use crate::dao::eo::{ForeignKey, UniqueKey};
use crate::dao::{calc_key_of_foreign_key, get_from_foreign_keys, get_from_unique_keys};
use anyhow::anyhow;
use idworker::IdWorkerError;
use regex::{Captures, Regex};
use robotech_macros::log_call;
use sea_orm::DbErr;
use std::sync::LazyLock;
use std::time::SystemTimeError;

/// # 正则匹配重复键错误-Postgres
/// 格式: duplicate key value violates unique constraint "...", detail: Some("Key (<字段名>)=(<字段值>) already exists."), ...
static REGEX_DUPLICATE_KEY_POSTGRES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"duplicate key value violates unique constraint \\"(?P<ak_name>[^']*)\\"", detail: Some\("Key \(([^)]+)\)=\((?P<value>[^)]*)\) already exists\."#)
        .expect("正则表达式错误")
});

/// # 正则匹配重复键错误-MySQL
/// 格式: Duplicate entry '<字段值>' for key '<字段名>'
static REGEX_DUPLICATE_KEY_MYSQL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Duplicate entry '(?P<value>[^']+)' for key '(?P<ak_name>[^']*)'"#)
        .expect("正则表达式错误")
});

/// # 正则匹配插入(或更新)操作违反了约束条件错误-Postgres
/// 格式: insert or update on table "..." violates foreign key constraint "..."
static REGEX_INSERT_VIOLATE_FK_POSTGRES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"insert or update on table \\"(?P<fk_table>[A-Za-z_0-9]+)\\" violates foreign key constraint \\"fk_(?P<fk_column>[A-Za-z_0-9]+)__from__(?P<pk_table>[A-Za-z_0-9]+)"#).expect("正则表达式错误")
});

/// # 正则匹配插入(或更新)操作违反了约束条件错误-MySQL
/// 格式: Cannot add or update a child row: a foreign key constraint fails (`db_name`.`table_name`, CONSTRAINT `fk_column_name` FOREIGN KEY (`column_name`) REFERENCES `ref_table_name`)
static REGEX_INSERT_VIOLATE_FK_MYSQL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Cannot add or update a child row: a foreign key constraint fails \(`[A-Za-z_0-9]+`\.`(?P<fk_table>[A-Za-z_0-9]+)`, CONSTRAINT `[A-Za-z_0-9]+` FOREIGN KEY \(`(?P<fk_column>[A-Za-z_0-9]+)`\) REFERENCES `(?P<pk_table>[A-Za-z_0-9]+)`"#).expect("正则表达式错误")
});

/// # 正则匹配删除(或更新)操作违反了约束条件错误-Postgres
/// 格式（`on delete no action`）: update or delete on table "..." violates foreign key constraint "..." on table "..."
/// 格式（`on delete restrict`）: update or delete on table "..." violates RESTRICT setting of foreign key constraint "..." on table "..."
///
/// 两种约束动作的报错措辞不同：`NO ACTION` 直接是 `violates foreign key constraint`，
/// 而 `RESTRICT` 会多出 `RESTRICT setting of`。这里把这段做成可选分组，否则
/// `on delete restrict` 的删除冲突匹配不上，会退化成运行时错误（接口 500），
/// 而不是「关联仍被引用」的可读提示。
static REGEX_DELETE_VIOLATE_FK_POSTGRES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"update or delete on table \\"(?P<pk_table>[A-Za-z_0-9]+)\\" violates (?:RESTRICT setting of )?foreign key constraint \\"fk_(?P<fk_column>[A-Za-z_0-9]+)__from__[A-Za-z_0-9]+\\" on table \\"(?P<fk_table>[A-Za-z_0-9]+)\\""#).expect("正则表达式错误")
});

/// # 正则匹配删除(或更新)操作违反了约束条件错误-MySQL
/// 格式:
static REGEX_DELETE_VIOLATE_FK_MYSQL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"Cannot delete or update a parent row: a foreign key constraint fails \(`[A-Za-z_0-9]+`\.`(?P<fk_table>[A-Za-z_0-9]+)`, CONSTRAINT `[A-Za-z_0-9]+` FOREIGN KEY \(`(?P<fk_column>[A-Za-z_0-9]+)`\) REFERENCES `(?P<pk_table>[A-Za-z_0-9]+)`"#).expect("正则表达式错误")
});

/// # 自定义数据访问层的错误枚举
///
/// 该枚举定义了数据访问层可能遇到的各种错误类型，包括运行时错误、重复键约束违反、
/// 外键约束违反、数据库错误与初始化状态错误等。这些错误类型用于在数据访问层
/// 统一处理各种异常情况，并提供清晰的错误信息反馈给调用方。
///
/// ## 错误类型说明
/// - `Runtime`: 表示运行时错误，通常包装任意 `anyhow` 错误
/// - `DuplicateKey`: 表示违反了唯一性约束，携带唯一键元数据与冲突值
/// - `InsertViolateFk` / `DeleteViolateFk`: 表示插入或删除（更新）操作违反了外键约束
/// - `Db`: 表示底层数据库操作发生的错误
/// - `NotInitialized` / `AlreadyInitialized`: 表示注册表等资源未初始化或重复初始化的错误
#[derive(Debug, thiserror::Error)]
pub enum DaoError {
    #[error("运行时错误: {0}")]
    Runtime(#[from] anyhow::Error),
    #[error("获取DB_CONN错误")]
    GetDbConn(),
    #[error("系统时钟错误: {0}")]
    SystemTime(#[from] SystemTimeError),
    #[error("ID工作者错误: {0}")]
    IdWorker(#[from] IdWorkerError),
    #[error("重复键错误: {0} -> {1}")]
    DuplicateKey(UniqueKey, String),
    #[error("插入(或更新)操作违反了数据库外键约束条件: {0}")]
    InsertViolateFk(ForeignKey),
    #[error("删除(或更新)操作违反了数据库外键约束条件: {0}")]
    DeleteViolateFk(ForeignKey),
    #[error("数据库错误: {0}")]
    Db(#[from] DbErr),
    #[error("未初始化错误: {0}")]
    NotInitialized(String),
    #[error("已经初始化错误: {0}")]
    AlreadyInitialized(String),
}

impl DaoError {
    /// # 处理数据库错误，并转换为数据访问层错误
    ///
    /// 将数据库层返回的错误（`DbErr`）解析并转换为 `DaoError`，能够识别
    /// PostgreSQL 与 MySQL 的重复键、外键约束违反错误格式，并转换为携带
    /// 业务字段信息的 `DuplicateKey`、`InsertViolateFk`、`DeleteViolateFk` 变体。
    ///
    /// ## 参数
    /// * `db_err` - 数据库错误对象
    ///
    /// ## 返回值
    /// 返回对应的 `DaoError` 错误对象
    #[log_call(level = warn, mode = enter)]
    pub fn parse_db_err(db_err: DbErr) -> DaoError {
        let db_err_string = format!("{:?}", db_err);
        if let Some(caps) = REGEX_DUPLICATE_KEY_POSTGRES.captures(&db_err_string) {
            // 正则匹配重复键错误-Postgres
            return Self::parse_duplicate_key(caps);
        } else if let Some(caps) = REGEX_DUPLICATE_KEY_MYSQL.captures(&db_err_string) {
            // 正则匹配重复键错误-MySQL
            return Self::parse_duplicate_key(caps);
        } else if let Some(caps) = REGEX_INSERT_VIOLATE_FK_POSTGRES.captures(&db_err_string) {
            // 正则匹配插入操作违反了约束条件错误-Postgres
            return Self::parse_insert_violate_fk(caps);
        } else if let Some(caps) = REGEX_INSERT_VIOLATE_FK_MYSQL.captures(&db_err_string) {
            // 正则匹配插入操作违反了约束条件错误-MySQL
            return Self::parse_insert_violate_fk(caps);
        } else if let Some(caps) = REGEX_DELETE_VIOLATE_FK_POSTGRES.captures(&db_err_string) {
            // 正则匹配删除操作违反了约束条件错误-Postgres
            return Self::parse_delete_violate_fk(caps);
        } else if let Some(caps) = REGEX_DELETE_VIOLATE_FK_MYSQL.captures(&db_err_string) {
            // 正则匹配删除操作违反了约束条件错误-MySQL
            return Self::parse_delete_violate_fk(caps);
        }

        DaoError::from(db_err)
    }

    /// # 从正则匹配中抓取有用信息转换成重复键错误
    ///
    /// 该函数用于从正则表达式匹配结果中提取重复键错误的相关信息，
    /// 包括冲突的列名和值，并通过唯一键注册表转换为业务层的字段名，
    /// 最终构造出一个包含字段名和冲突值的 `DuplicateKey` 错误。
    ///
    /// ## 参数
    /// * `caps` - 正则表达式匹配结果，包含 `ak_name` 和 `value` 两个命名捕获组
    ///
    /// ## 返回值
    /// 返回一个包含字段名和冲突值的 `DaoError::DuplicateKey` 错误
    fn parse_duplicate_key(caps: Captures) -> DaoError {
        let ak_name = caps["ak_name"].to_lowercase().to_string();
        let value = caps["value"].to_string();
        let unique_filed = match get_from_unique_keys(&ak_name) {
            Ok(Some(unique_filed)) => unique_filed,
            // 注册表里没有这个约束名：主键（MySQL 的 PRIMARY、没登记的 pk_*）、
            // 手工建的索引、或别的服务建的表。这里不能退化成运行时错误——
            // 那会让接口 500，日志里只剩一句「获取unique字段列表错误」，
            // 真正的原因（某列/主键重复）反而看不到。用约束名兜底构造重复键错误，
            // 调用方仍能收到「已存在」的提示。
            Ok(None) => {
                let (key_name, key_remark) = if ak_name == "primary" {
                    ("id".to_string(), "主键".to_string())
                } else {
                    (ak_name.clone(), format!("约束{ak_name}"))
                };
                return DaoError::DuplicateKey(
                    UniqueKey::builder()
                        .table(ak_name.clone())
                        .key_name(key_name)
                        .key_remark(key_remark)
                        .build(),
                    value,
                );
            }
            Err(e) => {
                return DaoError::from(anyhow!(format!("获取unique字段列表错误: {e}")));
            }
        };

        DaoError::DuplicateKey(unique_filed.clone(), value)
    }

    /// # 从正则匹配中解析外键元数据
    ///
    /// 从正则表达式匹配结果中提取外键表名、外键列名与主键表名，
    /// 通过外键注册表查询对应的 `ForeignKey` 元数据。
    ///
    /// ## 参数
    /// * `caps` - 正则表达式匹配结果，包含 `fk_table`、`fk_column`、`pk_table` 命名捕获组
    ///
    /// ## 返回值
    /// 查询成功返回 `Ok(ForeignKey)`；注册表里没有这条外键时，用报错里解析到的
    /// 表名与列名兜底构造一个（注释为空），调用方仍能看到「谁拦住了这次删除」；
    /// 注册表未初始化时返回 `Err(DaoError)`
    fn parse_violate_fk(caps: Captures) -> Result<ForeignKey, DaoError> {
        let fk_table = caps["fk_table"].to_string();
        let fk_column = caps["fk_column"].to_string();
        let pk_table = caps["pk_table"].to_string();

        let key = calc_key_of_foreign_key(&fk_table, &fk_column, &pk_table);

        let foreign_key = match get_from_foreign_keys(&key) {
            Ok(Some(foreign_key)) => foreign_key.clone(),
            Ok(None) => {
                // 注册表里没有这条外键：要么实体 DAO 没声明 `foreign_keys`，要么库里
                // 的约束比模型多一条。表名与列名都是数据库在报错里直接给的，照实
                // 拼一条出来，错误仍然是「删除/插入违反了外键约束 + 是谁挡的」；
                // 退化成「{key}不存在」只会把真正的冲突藏起来，调用方既看不到
                // 哪张表拦的，也没法据此处理。
                return Ok(ForeignKey::builder()
                    .fk_table(fk_table)
                    .fk_table_comment(String::new())
                    .fk_column(fk_column)
                    .pk_table(pk_table)
                    .pk_table_comment(String::new())
                    .build());
            }
            Err(e) => {
                return Err(DaoError::from(anyhow!(format!(
                    "获取foreign key列表错误: {e}"
                ))))?;
            }
        };

        Ok(foreign_key)
    }

    /// 将外键约束违反匹配结果转换为 `InsertViolateFk` 错误
    fn parse_insert_violate_fk(caps: Captures) -> DaoError {
        match Self::parse_violate_fk(caps) {
            Ok(foreign_key) => DaoError::InsertViolateFk(foreign_key),
            Err(e) => e,
        }
    }

    /// 将外键约束违反匹配结果转换为 `DeleteViolateFk` 错误
    fn parse_delete_violate_fk(caps: Captures) -> DaoError {
        match Self::parse_violate_fk(caps) {
            Ok(foreign_key) => DaoError::DeleteViolateFk(foreign_key),
            Err(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SeaORM 用 `{:?}` 打印底层错误，消息里的引号会被转义成 `\"`，这里照样还原。
    fn debug_view(pg_message: &str) -> String {
        pg_message.replace('"', "\\\"")
    }

    /// `on delete restrict`：PG 会多出 `RESTRICT setting of`，删除父行时必须能识别，
    /// 否则退化成运行时错误（接口 500）。
    #[test]
    fn delete_violate_fk_matches_restrict_setting() {
        let msg = debug_view(
            r#"update or delete on table "dtw_control_point_group" violates RESTRICT setting of foreign key constraint "fk_group_id__from__dtw_control_point_group" on table "dtw_control_point""#,
        );
        let caps = REGEX_DELETE_VIOLATE_FK_POSTGRES
            .captures(&msg)
            .expect("on delete restrict 的报错应能匹配");
        assert_eq!(&caps["pk_table"], "dtw_control_point_group");
        assert_eq!(&caps["fk_column"], "group_id");
        assert_eq!(&caps["fk_table"], "dtw_control_point");
    }

    /// `on delete no action`（默认）：措辞里没有 `RESTRICT setting of`，不能回归。
    #[test]
    fn delete_violate_fk_matches_no_action() {
        let msg = debug_view(
            r#"update or delete on table "dtw_control_point_group" violates foreign key constraint "fk_group_id__from__dtw_control_point_group" on table "dtw_control_point""#,
        );
        let caps = REGEX_DELETE_VIOLATE_FK_POSTGRES
            .captures(&msg)
            .expect("on delete no action 的报错应能匹配");
        assert_eq!(&caps["pk_table"], "dtw_control_point_group");
        assert_eq!(&caps["fk_column"], "group_id");
        assert_eq!(&caps["fk_table"], "dtw_control_point");
    }

    /// 不相干的错误信息不能误匹配。
    #[test]
    fn delete_violate_fk_ignores_irrelevant_message() {
        let msg = debug_view(r#"duplicate key value violates unique constraint "ak_geo_coord""#);
        assert!(REGEX_DELETE_VIOLATE_FK_POSTGRES.captures(&msg).is_none());
    }

    /// 注册表里没有这条外键时必须兜底：表名与列名是数据库在报错里给的，照实
    /// 拼出来仍能说清「是哪张表的哪一列挡住了删除」。退化成「{key}不存在」会把
    /// 真正的冲突藏起来，调用方连是哪张表都看不到。
    #[test]
    fn delete_violate_fk_falls_back_when_not_registered() {
        // 已初始化就说明别的测试先跑过，注册表同样可用
        let _ = crate::dao::init_foreign_keys();
        let msg = debug_view(
            r#"update or delete on table "alarm_alert" violates RESTRICT setting of foreign key constraint "fk_alert_id__from__alarm_alert" on table "alarm_event_log""#,
        );
        let caps = REGEX_DELETE_VIOLATE_FK_POSTGRES
            .captures(&msg)
            .expect("on delete restrict 的报错应能匹配");

        let text = DaoError::parse_delete_violate_fk(caps).to_string();
        assert!(text.contains("alarm_event_log"), "要能看出谁拦的: {text}");
        assert!(text.contains("alert_id"), "要能看出拦在哪一列: {text}");
        assert!(!text.contains("不存在"), "不该退化成「键不存在」: {text}");
    }
}
