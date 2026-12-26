//! 列值去重查询（列筛选「数据库值筛选」的取数底座）
//!
//! 列表的列筛选多选最终下发成 Bean Searcher 的等值 / `il`（IN）条件；
//! 「数据库值筛选」只是把枚举值清单的来源换成服务端去重查询：打开面板时按
//! 当前数据范围取该列实际存在的值，勾选后仍走同一条筛选链路。
//!
//! 安全边界（白名单）由 `#[crud_dto]` 生成的 `VALUE_FILTER_FIELDS` 在 svc 层
//! 校验，本模块只负责按实体列查询，调用前必须已完成白名单校验。

use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;
#[cfg(feature = "openapi")]
use utoipa::ToSchema;

/// 数据库值筛选默认返回条数
pub const COLUMN_VALUES_DEFAULT_LIMIT: u32 = 50;
/// 数据库值筛选服务端允许的最大返回条数
pub const COLUMN_VALUES_MAX_LIMIT: u32 = 200;

/// # 列值候选项
///
/// `value` 是数据库列值转成的字符串（与前端回传筛选参数的类型转换口径一致）；
/// `count` 仅在 `_withCount=1/true` 时返回。
#[skip_serializing_none]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnValueItem {
    /// 列值（统一转字符串）
    pub value: String,
    /// 命中行数（仅在 `_withCount` 开启时返回）
    pub count: Option<i64>,
}

/// # 列值去重查询结果
///
/// 返回给 `GET {prefix}/search/values`（列筛选的「数据库值筛选」面板）。
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnValues {
    /// 查询的字段名（原样回显）
    pub field: String,
    /// 去重后的值列表（按值升序；`_withCount` 开启时按命中行数降序、值升序）
    pub values: Vec<ColumnValueItem>,
    /// 该列在当前范围内是否存在「为空」的值（字符列含 `NULL` 与空串）
    pub has_empty: bool,
    /// 是否还有未返回的值（结果已按 `_limit` 截断）
    pub truncated: bool,
}

/// # 查询指定列在给定条件下的去重值
///
/// 条件与列表 `search/page` 完全同源（调用方传入已叠加数据范围的 `Condition`）。
/// 空值不混入值列表，单独返回 `has_empty`；值搜索按字符串包含匹配（忽略大小写，
/// 通配符按字面量转义）。
///
/// ## 参数
/// * `db` - 数据库连接或事务
/// * `condition` - 已叠加数据范围的检索条件
/// * `field` - 实体列对应字段名
/// * `keyword` - 可选的按值搜索关键字
/// * `limit` - 返回条数上限（自动收敛到 `1..=COLUMN_VALUES_MAX_LIMIT`）
/// * `with_count` - 是否返回每个值的命中行数
///
/// ## 返回值
/// 返回去重值列表、是否存在空值与是否被截断
#[cfg(feature = "db")]
pub async fn query_column_values<C, E>(
    db: &C,
    condition: sea_orm::Condition,
    field: &str,
    keyword: Option<&str>,
    limit: u32,
    with_count: bool,
) -> Result<ColumnValues, crate::dao::DaoError>
where
    C: sea_orm::ConnectionTrait,
    E: sea_orm::EntityTrait,
{
    use sea_orm::sea_query::{ColumnType, Expr, Func, LikeExpr};
    use sea_orm::{ColumnTrait, Condition, ExprTrait, QueryFilter, QueryOrder, QuerySelect};

    let col = field
        .parse::<E::Column>()
        .map_err(|_| anyhow::anyhow!("字段 {field} 不是可用的实体列"))?;
    let column_type = col.def().get_column_type().clone();
    let is_text = matches!(
        column_type,
        ColumnType::Char(_) | ColumnType::String(_) | ColumnType::Text
    );
    let limit = limit.clamp(1, COLUMN_VALUES_MAX_LIMIT);
    let fetch_limit = u64::from(limit) + 1;

    let value_expr = || Expr::col(col).cast_as("text");

    // 「为空」：字符列含 NULL 与空串，其余类型只认 NULL；与值列表互斥展示
    let empty_condition = if is_text {
        Condition::any().add(col.is_null()).add(col.eq(""))
    } else {
        Condition::all().add(col.is_null())
    };
    let has_empty = E::find()
        .select_only()
        .expr_as(value_expr(), "value")
        .filter(condition.clone())
        .filter(empty_condition)
        .limit(1)
        .into_tuple::<Option<String>>()
        .all(db)
        .await
        .map_err(crate::dao::DaoError::parse_db_err)?
        .first()
        .is_some();

    let mut query = E::find()
        .select_only()
        .filter(condition)
        .filter(col.is_not_null());
    if is_text {
        // 空串并入「为空」口径，不混进值列表（前端「为空」条件按 `ey` = NULL OR ''）
        query = query.filter(col.ne(""));
    }
    if let Some(keyword) = keyword.map(str::trim).filter(|keyword| !keyword.is_empty()) {
        let pattern = crate::keyword::like_pattern(keyword);
        query = query.filter(
            Func::lower(value_expr())
                .like(LikeExpr::new(pattern).escape(crate::keyword::LIKE_ESCAPE_CHAR)),
        );
    }

    let (values, truncated) = if with_count {
        let rows = query
            .expr_as(value_expr(), "value")
            .column_as(col.count(), "value_count")
            .group_by(col)
            .order_by_desc(col.count())
            .order_by_asc(col)
            .limit(fetch_limit)
            .into_tuple::<(Option<String>, i64)>()
            .all(db)
            .await
            .map_err(crate::dao::DaoError::parse_db_err)?;
        let truncated = rows.len() as u64 > u64::from(limit);
        let values = rows
            .into_iter()
            .take(limit as usize)
            .filter_map(|(value, count)| {
                value.map(|value| ColumnValueItem {
                    value,
                    count: Some(count),
                })
            })
            .collect();
        (values, truncated)
    } else {
        let rows = query
            .expr_as(value_expr(), "value")
            .group_by(col)
            .order_by_asc(col)
            .limit(fetch_limit)
            .into_tuple::<Option<String>>()
            .all(db)
            .await
            .map_err(crate::dao::DaoError::parse_db_err)?;
        let truncated = rows.len() as u64 > u64::from(limit);
        let values = rows
            .into_iter()
            .take(limit as usize)
            .flatten()
            .map(|value| ColumnValueItem { value, count: None })
            .collect();
        (values, truncated)
    };

    Ok(ColumnValues {
        field: field.to_string(),
        values,
        has_empty,
        truncated,
    })
}
