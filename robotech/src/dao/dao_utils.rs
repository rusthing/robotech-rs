use crate::dao::{init_foreign_keys, init_unique_keys, DaoError};
use crate::db::get_db_conn;
use crate::keyword::{like_patterns, LIKE_ESCAPE_CHAR};
use anyhow::anyhow;
use sea_orm::sea_query::{Expr, Func, LikeExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbConn,
    ExprTrait, QueryOrder, TransactionTrait,
};
use std::sync::Arc;

/// # 初始化数据访问层
///
/// 初始化唯一键注册表和外键注册表，供 DAO 层错误解析、约束校验等功能使用。
///
/// ## 返回值
/// 初始化成功返回 `Ok(())`；注册表初始化失败或已初始化时返回 `DaoError`
pub fn init_dao() -> Result<(), DaoError> {
    init_unique_keys()?;
    init_foreign_keys()?;
    Ok(())
}

/// # 获取数据库连接引用
///
/// 若传入的 `db` 已存在则直接返回；否则从全局数据库连接池中获取并返回。
///
/// ## 参数
/// * `db` - 可选的数据库连接引用，由调用方传入
///
/// ## 返回值
/// 返回数据库连接引用；全局连接未初始化时返回 `DaoError::GetDbConn`
pub fn unwrap_db<C>(db: Option<Arc<C>>) -> Result<Arc<C>, DaoError>
where
    C: ConnectionTrait,
    Arc<C>: From<Arc<DatabaseConnection>>,
{
    // 传入的 db 已存在则直接返回
    if let Some(db) = db {
        Ok(db)
    } else {
        // 从全局连接池获取
        get_db_conn()
            .map_err(|_| DaoError::GetDbConn())
            .map(|conn| conn.into())
    }
}

/// # 开启数据库事务
///
/// 基于给定的数据库连接开启一个新事务。
///
/// ## 参数
/// * `db` - 数据库连接引用
///
/// ## 返回值
/// 返回新开启的事务对象
///
/// ## 错误
/// 底层数据库开启事务失败时返回 `DaoError::Db`
pub async fn begin_transaction(db: &DbConn) -> Result<DatabaseTransaction, DaoError> {
    Ok(db.begin().await?)
}

/// # 提交数据库事务
///
/// 提交给定的事务，事务中的变更将被持久化到数据库。
///
/// ## 参数
/// * `db` - 待提交的事务对象
///
/// ## 返回值
/// 提交成功返回 `Ok(())`
///
/// ## 错误
/// 底层数据库提交事务失败时返回 `DaoError::Db`
pub async fn commit_transaction(db: DatabaseTransaction) -> Result<(), DaoError> {
    db.commit().await?;
    Ok(())
}

/// # 关键字多字段模糊查询（多关键字 AND + 单关键字跨列 OR）
///
/// 关键字串按 [`crate::keyword::parse_keywords`] 的口径拆分（空白分隔、引号短语、
/// 大小写不敏感、`%`/`_`/`!` 按字面量转义）：
///
/// - 单个关键字在 `cols` 之间取 **OR**：任一列包含该关键字即命中；
/// - 多个关键字之间取 **AND**：每个关键字都命中才算命中。
///
/// 空串 / 纯空白不产生任何过滤条件（返回 `Condition::all()`，不拼 `%%` 全表 LIKE）。
/// 所有 LIKE 显式带 `ESCAPE '!'`，通配符按字面量匹配。
///
/// ## 参数
/// * `keyword` - 用户输入的原始关键字串（可含多个空格分隔的关键字）
/// * `cols` - 参与模糊匹配的字段集合
///
/// ## 返回值
/// 返回多关键字 AND 的条件；无关键字时返回空 `Condition::all()`
pub fn build_like_condition<T>(keyword: &str, cols: &[T]) -> Condition
where
    T: ColumnTrait,
{
    let patterns = like_patterns(keyword);
    patterns.iter().fold(Condition::all(), |condition, pattern| {
        condition.add(build_like_condition_any(pattern, cols))
    })
}

/// # 单个 LIKE 模式的跨列 OR 查询
///
/// 用 [`crate::keyword::like_pattern`] / [`crate::keyword::like_patterns`] 已生成好的
/// 模式（小写、已转义、`%...%`）在多个字段上构造 OR 条件；供带额外子查询分支的
/// 自定义关键字条件（如权限的 URN EXISTS）拼装多关键字 AND 时复用。
///
/// ## 参数
/// * `pattern` - 单个关键字对应的 LIKE 模式（必须由统一口径生成并配合 `ESCAPE '!'`）
/// * `cols` - 参与模糊匹配的字段集合
///
/// ## 返回值
/// 返回各字段 `lower(col) LIKE pattern ESCAPE '!'` 以 OR 连接的条件
pub fn build_like_condition_any<T>(pattern: &str, cols: &[T]) -> Condition
where
    T: ColumnTrait,
{
    cols.iter().fold(Condition::any(), |condition, col| {
        condition.add(
            Func::lower(Expr::col(*col))
                .like(LikeExpr::new(pattern.to_owned()).escape(LIKE_ESCAPE_CHAR)),
        )
    })
}

/// # 为查询追加排序条件
///
/// 解析 `order_by` 字符串并按顺序为查询追加升序/降序排序。
///
/// 排序字符串支持以英文逗号分隔多个排序字段，每个字段可附带 `:asc` 或 `:desc`
/// 后缀，未指定后缀时默认升序；字段名支持 `列名` 或 `表名.列名` 两种形式。
///
/// ## 参数
/// * `query` - 待追加排序条件的查询对象
/// * `order_by` - 可选的排序字符串，例如 `"created_at:desc,name"`；为 `None` 时原样返回
///
/// ## 返回值
/// 追加排序条件后的查询对象
///
/// ## 错误
/// 排序字段包含两个以上由 `.` 分隔的段时返回 `DaoError::Runtime`（`_order_by` 参数格式错误）
pub fn add_order_by<Q>(mut query: Q, order_by: &Option<String>) -> Result<Q, DaoError>
where
    Q: QueryOrder,
{
    if let Some(order_by) = order_by {
        for order_by in order_by.split(',') {
            let order_by = order_by.trim();
            // 解析排序方向：以 :desc 结尾为降序，否则为升序（:asc 可选）
            // 使用 strip_suffix 只移除后缀，避免误替换字段名中的 ":desc" 或 ":asc"
            let (col, order) = if let Some(col) = order_by.strip_suffix(":desc") {
                (col, false)
            } else if let Some(col) = order_by.strip_suffix(":asc") {
                (col, true)
            } else {
                (order_by, true)
            };
            // 解析列名：支持 "列名" 或 "表名.列名" 两种形式
            let col_parts: Vec<&str> = col.split('.').collect();
            let col = if col_parts.len() == 1 {
                Expr::col(col.to_string())
            } else if col_parts.len() == 2 {
                Expr::col((col_parts[0].to_string(), col_parts[1].to_string()))
            } else {
                return Err(DaoError::from(anyhow!(format!(
                    "_order_by 参数的格式错误：{order_by}"
                ))));
            };

            if order {
                query = query.order_by_asc(col);
            } else {
                query = query.order_by_desc(col);
            }
        }
    }
    Ok(query)
}