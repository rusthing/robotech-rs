//! # DAO 属性宏
//!
//! 实现 `#[dao(...)]` 属性宏的参数解析与代码生成，为 DAO 结构体生成标准的
//! 增删改查方法及唯一键、外键、模糊查询等元数据。

use proc_macro2::{Ident, Span, TokenStream};
use quote::{format_ident, quote};
use std::collections::HashSet;
use syn::parse::{Parse, ParseStream};
use syn::{Expr, ItemStruct, Lit, LitStr, Token, bracketed, parenthesized};
use wheel_rs::str_utils::{CamelFormat, split_camel_case};

/// 唯一键字段配置项
#[derive(Debug)]
struct UniqueKeyArgs {
    /// 唯一键的名称
    /// 如果是组合键，则用逗号分隔
    name: String,
    /// 唯一键的注释
    remark: String,
}

impl Parse for UniqueKeyArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // 解开圆括号
        let content;
        parenthesized!(content in input);

        let field_name: LitStr = content.parse()?;
        let _: Token![,] = content.parse()?;
        let field_remark: LitStr = content.parse()?;

        Ok(UniqueKeyArgs {
            name: field_name.value(),
            remark: field_remark.value(),
        })
    }
}

/// 外键配置项
#[derive(Debug)]
struct ForeignKeyArgs {
    /// 外键字段
    fk_column: String,
    /// 主键表
    pk_table: String,
    /// 主键表注释
    pk_table_remark: String,
}

impl Parse for ForeignKeyArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // 解开圆括号
        let content;
        parenthesized!(content in input);

        let fk_column: LitStr = content.parse()?;
        let _: Token![,] = content.parse()?;
        let pk_table: LitStr = content.parse()?;
        let _: Token![,] = content.parse()?;
        let pk_table_remark: LitStr = content.parse()?;

        Ok(ForeignKeyArgs {
            fk_column: fk_column.value(),
            pk_table: pk_table.value(),
            pk_table_remark: pk_table_remark.value(),
        })
    }
}

/// DAO方法生成宏参数解析
pub(super) struct DaoArgs {
    /// 唯一键
    unique_keys: Vec<UniqueKeyArgs>,
    /// 外键
    foreign_keys: Vec<ForeignKeyArgs>,
    /// 模糊匹配字段
    like_columns: Vec<Expr>,
    /// 关联表
    related_tables: Vec<Expr>,
    /// mo模块所在的crate路径
    mo_crate: Option<String>,
    /// 需要跳过的的方法名集合
    pub skip: HashSet<String>,
}

impl Parse for DaoArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut unique_keys = vec![];
        let mut foreign_keys = vec![];
        let mut like_columns = vec![];
        let mut related_tables = vec![];
        let mut mo_crate = None;
        let mut skip = HashSet::new();

        // 解析可选的参数列表
        while !input.is_empty() {
            // 解析标识符（参数名）
            let ident: Ident = input.parse()?;
            // 解析冒号或等号
            let lookahead = input.lookahead1();
            if lookahead.peek(Token![:]) {
                let _colon: Token![:] = input.parse()?;
            } else if lookahead.peek(Token![=]) {
                let _eq: Token![=] = input.parse()?;
            }

            if ident == "unique_keys" {
                let content;
                // 解开方括号
                bracketed!(content in input);
                let unique_keys_args = content.parse_terminated(UniqueKeyArgs::parse, Token![,])?;
                unique_keys = unique_keys_args.into_iter().collect();
            } else if ident == "foreign_keys" {
                let content;
                // 解开方括号
                bracketed!(content in input);
                let foreign_keys_args =
                    content.parse_terminated(ForeignKeyArgs::parse, Token![,])?;
                foreign_keys = foreign_keys_args.into_iter().collect();
            } else if ident == "like_columns" {
                let content;
                // 解开方括号
                bracketed!(content in input);
                // 解析逗号分隔的列表
                let parsed_args = content.parse_terminated(Expr::parse, Token![,])?;
                like_columns = parsed_args.into_iter().collect();
            } else if ident == "related_table" {
                let content;
                // 解开方括号
                bracketed!(content in input);
                // 解析逗号分隔的列表
                let parsed_args = content.parse_terminated(Expr::parse, Token![,])?;
                related_tables = parsed_args.into_iter().collect();
            } else if ident == "mo_crate" {
                let value: LitStr = input.parse()?;
                mo_crate = Some(value.value());
            } else if ident == "skip" {
                let content;
                bracketed!(content in input);
                let method_names = content.parse_terminated(Ident::parse, Token![,])?;
                for method_name in method_names {
                    skip.insert(method_name.to_string());
                }
            } else {
                let error_msg = format!("未知的参数：{}", ident);
                return Err(syn::Error::new_spanned(&ident, error_msg));
            }

            // 如果还有更多参数，跳过逗号
            if !input.is_empty() {
                let _comma: Token![,] = input.parse()?;
            }
        }

        Ok(DaoArgs {
            unique_keys,
            foreign_keys,
            like_columns,
            related_tables,
            mo_crate,
            skip,
        })
    }
}

pub(super) fn dao_macro(args: DaoArgs, input: ItemStruct) -> TokenStream {
    let DaoArgs {
        unique_keys,
        foreign_keys,
        like_columns,
        related_tables,
        mo_crate,
        skip,
    } = args;

    let struct_name = &input.ident;
    // 提取文档注释
    let struct_remark = input
        .attrs
        .iter()
        .filter_map(|attr| {
            if attr.path().is_ident("doc") {
                if let syn::Meta::NameValue(meta) = &attr.meta {
                    if let Expr::Lit(expr_lit) = &meta.value {
                        if let Lit::Str(lit_str) = &expr_lit.lit {
                            return Some(lit_str.value());
                        }
                    }
                }
            }
            None
        })
        .collect::<Vec<String>>();
    // 解析结构体的名称，必须是Dao结尾，符合大驼峰命名规范
    let struct_name_str = struct_name.to_string();
    if !struct_name_str.ends_with("Dao") {
        return syn::Error::new_spanned(struct_name, "Struct name must end with 'Dao'")
            .to_compile_error()
            .into();
    }
    let struct_name_split = split_camel_case(&struct_name_str, CamelFormat::Upper);
    if struct_name_split.is_err() {
        return syn::Error::new_spanned(
            struct_name,
            "Struct name must be a valid upper camel case",
        )
        .to_compile_error()
        .into();
    }
    let mut struct_name_split = struct_name_split.unwrap();
    struct_name_split.pop();
    let module_name = struct_name_split.join("_").to_lowercase();
    let module = format_ident!("{module_name}");
    // 数据范围注入要用的表名字面量：单独留一份，避免后面 table_name 被移动
    let scope_table_name = module_name.clone();
    let table_name = module_name;

    // 生成 use 导入
    // 主键条目恒有，因此 linkme 的 distributed_slice 属性总会被用到
    let generated_use_linkme = quote! {
        use linkme::distributed_slice;
    };

    // 生成 UNIQUE_KEYS（含恒有的主键条目）
    let generated_unique_keys = {
        let mut i = 0;
        let field_inits: Vec<TokenStream> = unique_keys
            .iter()
            .map(|field| {
                let fields_str = &field.name;
                let name_str = &field.remark;
                i += 1;
                let item_name = Ident::new(&format!("UNIQUE_FIELD_{}", i), Span::call_site());
                quote! {
                    #[distributed_slice(UNIQUE_KEYS_SLICE)]
                    static #item_name: (&str, &str, &str) = (#table_name, #fields_str, #name_str);
                }
            })
            .collect();
        // 主键也要登记：PostgreSQL 的主键约束名是 pk_{表名}，重复主键同样报 23505，
        // 不登记就会退化成「获取 unique 字段列表错误」的运行时错误（接口 500）
        let primary_item_name = Ident::new(
            &format!("PRIMARY_KEY_{}", table_name.to_uppercase()),
            Span::call_site(),
        );
        let unique_slice_import = if field_inits.is_empty() {
            quote! {}
        } else {
            quote! { use robotech::dao::UNIQUE_KEYS_SLICE; }
        };

        quote! {
            use robotech::dao::PRIMARY_KEYS_SLICE;
            #unique_slice_import
            #[distributed_slice(PRIMARY_KEYS_SLICE)]
            static #primary_item_name: (&str, &str) = (#table_name, "主键");
            #(#field_inits)*
        }
    };

    // 生成 FOREIGN_KEYS
    let generated_foreign_keys = if foreign_keys.is_empty() {
        quote! {}
    } else {
        let fk_table = table_name;
        let table_remark = if struct_remark.is_empty() {
            // 检查是否有文档注释，没有则报错
            return syn::Error::new_spanned(
                &struct_name,
                "结构体必须添加文档注释，例如：/// 表描述信息",
            )
            .to_compile_error();
        } else {
            struct_remark[0].clone()
        };
        let fk_table_remark = table_remark;
        let mut i = 0;
        let field_inits: Vec<TokenStream> = foreign_keys
            .iter()
            .map(|key| {
                let fk_column = &key.fk_column;
                let pk_table = &key.pk_table;
                let pk_table_comment = &key.pk_table_remark;
                i += 1;
                let item_name = Ident::new(&format!("FOREIGN_KEY_{}", i), Span::call_site());
                quote! {
                    #[distributed_slice(FOREIGN_KEYS_SLICE)]
                    static #item_name: (&str, &str, &str, &str, &str) =
                        (#fk_table, #fk_table_remark, #fk_column, #pk_table, #pk_table_comment);
                }
            })
            .collect();

        quote! {
            use robotech::dao::FOREIGN_KEYS_SLICE;
            #(#field_inits)*
        }
    };

    // 生成成员变量
    let mut generated_members = Vec::new();

    // 数据范围注入：机制在框架、语义在业务。未注册策略时全部透明。
    generated_members.push(quote! {
        /// # 把业务注册的数据范围条件叠加到查询条件
        ///
        /// 由 `#[dao]` 宏生成，表名按实体模块名推导，业务侧无需声明。
        fn __data_scope_condition(condition: Condition) -> Condition {
            robotech::dao::data_scope_condition(#scope_table_name, condition)
        }

        /// # 只取数据范围条件（按主键查询等没有原条件的路径）
        fn __data_scope_only() -> Condition {
            robotech::dao::data_scope_only(#scope_table_name)
        }

        /// # 当前表是否启用了数据范围
        fn __has_data_scope() -> bool {
            robotech::dao::has_data_scope(#scope_table_name)
        }
    });

    // 生成 LIKE_COLUMNS
    generated_members.push(quote! {
        /// # 模糊查询列
        pub const LIKE_COLUMNS: &[Column] = &[#(#like_columns),*];
    });
    // 生成 RELATED_TABLES
    if !related_tables.is_empty() {
        generated_members.push(quote! {
            /// # 关联表
            pub const RELATED_TABLES: &[&str] = &[#(#related_tables),*];
        })
    }

    // 生成insert方法
    if !skip.contains("insert") {
        generated_members.push(quote! {
            /// # 插入记录
            ///
            /// 此函数负责向数据库中插入一个新的记录。它会自动处理以下逻辑：
            /// - 如果记录 ID 未设置（默认值），则生成一个新的唯一 ID
            /// - 如果创建时间戳未设置（或传了 0），则设置当前时间为创建和更新时间
            /// - 将更新者 ID 设置为创建者 ID（因为是新建记录）
            ///
            /// ## 参数
            /// * `active_model` - 包含待插入数据的 ActiveModel 实例
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回插入后的完整 Model 实例，如果插入失败则返回相应的错误信息
            pub async fn insert<C>(mut active_model: ActiveModel, db: &C) -> Result<Model, DaoError>
            where
                C: ConnectionTrait,
            {
                // 当id为默认值(0)时生成ID
                if active_model.id.is_not_set() {
                    active_model.id = ActiveValue::set(idworker::next_id()? as i64);
                }
                // 时间为 0 与未设置等价。
                // `_current_ms` 是「调用方时间」这一可选入参（DTO 里是
                // `Option<U64>`，映射到 create_ms / update_ms）：默认不传，
                // 由服务端在落库时补。传了 0 只可能是调用方漏填（拼 DTO 时
                // `Some(U64(0))`、或者上游把空值当成了 0），而 0 不是合法
                // 时间戳——落库后整条记录的审计时间就永久废了，没有任何调用
                // 方会想要这个结果，所以在这里统一回到「未设置」。
                if matches!(
                    active_model.create_ms,
                    ActiveValue::Set(0) | ActiveValue::Unchanged(0)
                ) {
                    active_model.create_ms = ActiveValue::NotSet;
                }
                // 当创建时间未设置时补上当前时间
                if active_model.create_ms.is_not_set() {
                    active_model.create_ms =
                        ActiveValue::set(wheel_rs::time_utils::now_ms() as i64);
                }
                // 修改时间独立判断：新增即创建，两者取同一个值。
                // 不能把这段挂在上面 `create_ms.is_not_set()` 里——调用方显式传了
                // `_current_ms`（映射到 create_ms）时，上面的分支不会进入，
                // update_ms 就留成 NotSet，插入直接撞非空约束
                if active_model.update_ms.is_not_set() {
                    active_model.update_ms = active_model.create_ms.clone();
                }
                // 添加时更新者就是创建者
                active_model.updater_id = active_model.creater_id.clone();
                // 执行数据库插入操作
                active_model
                    .insert(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成update方法
    if !skip.contains("update") {
        generated_members.push(quote! {
            /// # 更新记录
            ///
            /// 此函数负责更新数据库中的现有记录。它会自动处理以下逻辑：
            /// - 如果更新时间戳未设置（或传了 0），则设置当前时间为更新时间
            /// - 更新完成后，重新查询并返回更新后的完整记录
            ///
            /// ## 参数
            /// * `active_model` - 包含待更新数据的 ActiveModel 实例
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回更新后的完整 Model 实例，如果更新失败则返回相应的错误信息
            pub async fn update<C>(mut active_model: ActiveModel, db: &C) -> Result<Model, DaoError>
            where
                C: ConnectionTrait,
            {
                // 数据范围：目标行不在可见范围内时直接拒绝，避免绕过列表过滤改数据
                let __scope_id = match &active_model.id {
                    ActiveValue::Set(v) | ActiveValue::Unchanged(v) => *v,
                    ActiveValue::NotSet => {
                        return Err(DaoError::Runtime(::anyhow::anyhow!(
                            "数据范围校验需要 id"
                        )));
                    }
                };
                if Self::__has_data_scope() {
                    let __allowed = Entity::find_by_id(__scope_id)
                        .filter(Self::__data_scope_only())
                        .one(db)
                        .await
                        .map_err(DaoError::parse_db_err)?;
                    if __allowed.is_none() {
                        return Err(DaoError::Runtime(::anyhow::anyhow!(
                            "目标记录不在数据范围内，禁止修改"
                        )));
                    }
                }
                // 保护创建者信息不能被修改
                active_model.creater_id = ActiveValue::NotSet;
                active_model.create_ms = ActiveValue::NotSet;
                // 同 insert：0 不是合法时间戳，视作未设置交给服务端时钟
                if matches!(
                    active_model.update_ms,
                    ActiveValue::Set(0) | ActiveValue::Unchanged(0)
                ) {
                    active_model.update_ms = ActiveValue::NotSet;
                }
                // 当修改时间未设置时，设置修改时间
                if active_model.update_ms.is_not_set() {
                    let now = ActiveValue::set(wheel_rs::time_utils::now_ms() as i64);
                    active_model.update_ms = now;
                }
                // 执行数据库更新操作
                active_model
                    .update(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成delete方法
    if !skip.contains("delete") {
        generated_members.push(quote! {
        /// # 删除记录
        ///
        /// 此函数负责根据关键字段删除相应的记录
        ///
        /// ## 参数
        /// * `active_model` - 包含待删除数据的 ActiveModel 实例
        /// * `db` - 数据库连接 trait 对象
        ///
        /// ## 返回值
        /// 如果删除成功则返回 Ok(())，如果删除失败则返回相应的错误信息
        pub async fn delete<C>(active_model: ActiveModel, db: &C) -> Result<sea_orm::DeleteResult, DaoError>
        where
            C: ConnectionTrait,
        {
            // 数据范围：与 update 同口径，越权删除直接拒绝
            let __scope_id = match &active_model.id {
                ActiveValue::Set(v) | ActiveValue::Unchanged(v) => *v,
                ActiveValue::NotSet => {
                    return Err(DaoError::Runtime(::anyhow::anyhow!(
                        "数据范围校验需要 id"
                    )));
                }
            };
            if Self::__has_data_scope() {
                let __allowed = Entity::find_by_id(__scope_id)
                    .filter(Self::__data_scope_only())
                    .one(db)
                    .await
                    .map_err(DaoError::parse_db_err)?;
                if __allowed.is_none() {
                    return Err(DaoError::Runtime(::anyhow::anyhow!(
                        "目标记录不在数据范围内，禁止删除"
                    )));
                }
            }
            active_model
                .delete(db)
                .await
                .map_err(|e| DaoError::parse_db_err(e))
        }
    });
    }

    // 生成sync方法（单向同步：不存在则插入，存在则按版本门槛更新）
    if !skip.contains("sync") {
        generated_members.push(quote! {
            /// # 单向同步：不存在则插入，存在则按版本门槛更新
            ///
            /// 按主键同步：id 不存在时插入（首次复制），存在时只在
            /// 「存储的 `update_ms` < 传入 `update_ms`」时才真正改写——否则
            /// （本地更新或版本相同）影响 0 行、不报错。用于多源同步时只接受
            /// 比本地更新的写入，迟到/乱序/重复的重放被静默丢弃，不会把新数据覆盖成旧数据。
            ///
            /// - 审计字段（`creater_id`/`create_ms`/`updater_id`/`update_ms`）必须显式传入
            ///   （来自 SyncDto）；插入时四者一并落库，更新时创建者信息与创建时间被锁死、
            ///   只刷新更新者与版本号；
            /// - 只写 `ActiveValue::Set` 的字段（天然部分更新）；
            /// - 返回受影响行数：1=已插入/已应用，0=被版本门槛拦下（本地更新）。
            pub async fn sync<C>(active_model: ActiveModel, db: &C) -> Result<u64, DaoError>
            where
                C: ConnectionTrait,
            {
                // 版本号必须带：来自调用方的 SyncDto.update_ms
                let version = match active_model.update_ms {
                    ActiveValue::Set(v) | ActiveValue::Unchanged(v) => v,
                    ActiveValue::NotSet => {
                        return Err(DaoError::Runtime(::anyhow::anyhow!(
                            "sync 需要 update_ms 版本号"
                        )));
                    }
                };
                let id_val = match active_model.id {
                    ActiveValue::Set(v) | ActiveValue::Unchanged(v) => v,
                    ActiveValue::NotSet => {
                        return Err(DaoError::Runtime(::anyhow::anyhow!(
                            "sync 需要 id"
                        )));
                    }
                };
                // 这两个 trait/类型只在本方法用到，函数级导入——
                // 宏注入的 use 落在模块级，会跟用户手写的 `use sea_orm::ColumnTrait` 撞名（E0252）
                use sea_orm::{ColumnTrait, Update};
                // 更新分支：锁死创建者信息，不能被同步改写；
                // 插入分支保留原始 active_model（creater_id/create_ms 为 Set）。
                let mut update_model = active_model.clone();
                update_model.creater_id = ActiveValue::NotSet;
                update_model.create_ms = ActiveValue::NotSet;
                // 原子条件更新：UPDATE ... SET <Set 字段> WHERE id = ? AND update_ms < ?
                // `.set()` 只会把 ActiveValue::Set 的字段写进 SET 子句
                let mut __update = Update::many(Entity)
                    .set(update_model)
                    .filter(Column::Id.eq(id_val))
                    .filter(Column::UpdateMs.lt(version));
                if Self::__has_data_scope() {
                    __update = __update.filter(Self::__data_scope_only());
                }
                let rows = __update
                    .exec(db)
                    .await
                    .map_err(DaoError::parse_db_err)?
                    .rows_affected;
                if rows > 0 {
                    return Ok(rows);
                }

                // 影响 0 行有两种可能：记录不存在（需要插入）或版本门槛拦下（保持现状）。
                // 用一次查询区分两者，避免把「本地更新」误判成「需要插入」。
                let exists = Entity::find_by_id(id_val)
                    .one(db)
                    .await
                    .map_err(DaoError::parse_db_err)?;
                if exists.is_some() {
                    // 记录存在但版本不新：被版本门槛拦下，保持现状
                    return Ok(0);
                }

                // 记录不存在：插入（首次复制），审计字段来自请求体（active_model 未动过）
                active_model
                    .insert(db)
                    .await
                    .map(|_| 1)
                    .map_err(DaoError::parse_db_err)
            }
        });
    }

    // 生成delete_by_condition方法
    if !skip.contains("delete_by_condition") {
        generated_members.push(quote! {
            /// # 删除记录
            ///
            /// 根据提供的查询参数删除数据库中的记录
            ///
            /// ## 参数
            /// - `condition`: 查询条件
            /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
            ///
            /// ## 返回值
            /// - `Result<DeleteResult, DaoError>` - 删除结果
            pub async fn delete_by_condition<C>(
                condition: Condition,
                db: &C,
            ) -> Result<DeleteResult, DaoError>
            where
                C: ConnectionTrait,
            {
                Entity::delete_many()
                    .filter(Self::__data_scope_condition(condition))
                    .exec(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成get_by_id方法
    if !skip.contains("get_by_id") {
        generated_members.push(quote! {
            /// # 根据ID查询相应记录
            ///
            /// 此函数负责根据提供的ID从数据库中查询对应的记录
            ///
            /// ## 参数
            /// * `id` - 要查询的记录的ID
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 查询成功，如果记录存在，返回查询到的完整 Model 实例，如果不存在返回None; 查询失败则返回相应的错误信息
            pub async fn get_by_id<C, M>(id: U64, db: &C) -> Result<Option<M>, DaoError>
            where
                C: ConnectionTrait,
                M: FromQueryResult,
            {
                let mut __query = Entity::find_by_id(id.value() as i64);
                if Self::__has_data_scope() {
                    __query = __query.filter(Self::__data_scope_only());
                }
                __query
                    .into_model::<M>()
                    .one(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成get_by_condition方法
    if !skip.contains("get_by_condition") {
        generated_members.push(quote! {
        /// # 获取记录
        ///
        /// 根据提供的查询条件获取数据库中的记录
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
        ///
        /// ## 返回值
        /// - `Result<Ro<Model>, DaoError>` - 查询结果封装为Model对象，如果查询成功则返回封装了Model的Ro对象，否则返回错误信息
        pub async fn get_by_condition<C, M>(condition: Condition, db: &C) -> Result<Option<M>, DaoError>
        where
            C: ConnectionTrait,
            M: FromQueryResult,
        {
            Entity::find()
                .filter(Self::__data_scope_condition(condition))
                .into_model::<M>()
                .one(db)
                .await
                .map_err(|e| DaoError::parse_db_err(e))
        }
    });
    }

    // 生成count_by_condition方法
    if !skip.contains("count_by_condition") {
        generated_members.push(quote! {
        /// # 根据条件统计记录数量
        ///
        /// 只做 `SELECT count(*)`，不取行、不排序、不分页，适用于只需要总数
        /// 的场景（如大屏统计、分页前的总量校验）。条件口径与 `list_by_condition`
        /// 一致：同样会叠加数据范围条件，同样吃 `Condition`。
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `db`: 数据库连接
        ///
        /// ## 返回值
        /// 返回符合条件的记录数（U64）；查询失败返回相应的错误信息
        pub async fn count_by_condition<C>(condition: Condition, db: &C) -> Result<U64, DaoError>
        where
            C: ConnectionTrait,
        {
            Entity::find()
                .filter(Self::__data_scope_condition(condition))
                .count(db)
                .await
                .map(U64)
                .map_err(|e| DaoError::parse_db_err(e))
        }
    });
    }

    // 生成list_by_condition方法
    if !skip.contains("list_by_condition") {
        generated_members.push(quote! {
        /// # 查询记录列表
        ///
        /// 根据提供的查询条件查询数据库中的记录列表
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `order_by`: 排序字段
        /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
        ///
        /// ## 返回值
        /// - `Result<Option<Model>, DaoError>` - 查询结果封装为Model对象的列表，如果查询成功则返回封装了Model的列表，否则返回错误信息
        pub async fn list_by_condition<C, M>(condition: Condition, order_by: &Option<String>, db: &C) -> Result<Vec<M>, DaoError>
        where
            C: ConnectionTrait,
            M: FromQueryResult,
        {
            add_order_by(Entity::find().filter(Self::__data_scope_condition(condition)), order_by)?
                .into_model::<M>()
                .all(db)
                .await
                .map_err(|e| DaoError::parse_db_err(e))
        }
    });
    }

    // 生成page_by_condition方法
    if !skip.contains("page_by_condition") {
        generated_members.push(quote! {
        /// # 分页查询记录列表
        ///
        /// 根据提供的查询条件分页查询数据库中的记录列表
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `order_by`: 排序字段
        /// - `page_num`: 当前页码
        /// - `page_size`: 每页大小
        /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
        ///
        /// ## 返回值
        /// - `Result<Option<Model>, DaoError>` - 查询结果封装为Model对象的列表，如果查询成功则返回封装了Model的列表，否则返回错误信息
        pub async fn page_by_condition<C, M>(
            condition: Condition,
            order_by: &Option<String>,
            mut page_num: U64,
            mut page_size: U64,
            db: &C
        ) -> Result<(U64, U64, Vec<M>), DaoError>
        where
            C: ConnectionTrait,
            M: FromQueryResult + Send + Sync,
        {
            if page_num.value() < 1 {
                page_num = U64(1);
            }
            if page_size.value() < 1 { page_size = U64(1); }
            let paginator = add_order_by(Entity::find().filter(Self::__data_scope_condition(condition)), order_by)?
                .into_model::<M>()
                .paginate(db, page_size.value());
            let total  = paginator.num_items().await.map_err(DaoError::from)?;
            if total == 0 {
                return Ok((U64(1), U64(0), vec![]));
            }
            let total_pages = total / page_size.value() + if total % page_size.value() > 0 { 1 } else { 0 };
            if page_num.value() > total_pages {
                page_num = U64(total_pages);
            }
            let models = paginator
                .fetch_page(page_num.value() - 1)
                .await
                .map_err(|e| DaoError::parse_db_err(e))?;
            Ok((page_num, U64(total), models))
        }
    });
    }

    // 生成also_related相关方法
    // 从 related_tables 中提取表名
    let mut table_names = Vec::new();
    for expr in &related_tables {
        // 处理字符串字面量情况："oss_bucket"
        if let Expr::Lit(expr_lit) = expr {
            if let Lit::Str(lit_str) = &expr_lit.lit {
                table_names.push(lit_str.value());
            }
        }
    }

    // 生成 Entity 引用
    let entity_refs: Vec<TokenStream> = table_names
        .iter()
        .map(|table_name| {
            let module_ident = Ident::new(table_name, Span::call_site());
            quote! { #module_ident::Entity }
        })
        .collect();

    // 生成 find_with_related_calls 链式调用
    let find_with_related_calls: Vec<_> = entity_refs
        .iter()
        .map(|entity_ref| {
            quote! { .with(#entity_ref) }
        })
        .collect();

    // 生成get_ex_by_id方法
    if !skip.contains("get_ex_by_id") {
        generated_members.push(quote! {
            /// # 根据 ID 查询记录(附带获取关联表的信息)
            ///
            /// 此函数通过给定的 ID 查询单条记录，并同时获取关联的存储桶和对象信息
            ///
            /// ## 参数
            /// * `id` - 要查询的记录的唯一标识符
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回一个包含主记录和关联记录的元组的 Option，如果查询失败则返回相应的错误信息
            /// 如果未找到匹配记录，则返回 None
            pub async fn get_ex_by_id<C>(
                id: U64,
                db: &C,
            ) -> Result<Option<ModelEx>, DaoError>
            where
                C: ConnectionTrait,
            {
                let mut __query = Entity::load().filter_by_id(id.value() as i64);
                if Self::__has_data_scope() {
                    __query = __query.filter(Self::__data_scope_only());
                }
                __query
                    #(#find_with_related_calls)*
                    .one(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成get_ex_by_condition方法
    if !skip.contains("get_ex_by_condition") {
        generated_members.push(quote! {
        /// # 获取记录(附带获取关联表的信息)
        ///
        /// 根据提供的查询条件获取数据库中的记录
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
        ///
        /// ## 返回值
        /// - `Result<Option<ModelEx>, DaoError>` - 查询结果封装为Model对象，如果查询成功则返回封装了ModelEx的Option，否则返回错误信息
        pub async fn get_ex_by_condition<C>(condition: Condition, db: &C) -> Result<Option<ModelEx>, DaoError>
        where
            C: ConnectionTrait,
        {
            Entity::load()
                .filter(Self::__data_scope_condition(condition))
                #(#find_with_related_calls)*
                .one(db)
                .await
                .map_err(|e| DaoError::parse_db_err(e))
        }
    });
    }

    // 生成list_ex_by_condition方法
    if !skip.contains("list_ex_by_condition") {
        generated_members.push(quote! {
        /// # 查询记录列表(附带获取关联表的信息)
        ///
        /// 根据提供的查询条件查询数据库中的记录列表
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `order_by`: 排序字段
        /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
        ///
        /// ## 返回值
        /// - `Result<Option<ModelEx>, DaoError>` - 查询结果封装为Model对象的列表，如果查询成功则返回封装了ModelEx的列表，否则返回错误信息
        pub async fn list_ex_by_condition<C>(condition: Condition, order_by: &Option<String>, db: &C) -> Result<Vec<ModelEx>, DaoError>
        where
            C: ConnectionTrait,
        {
            add_order_by(Entity::load().filter(Self::__data_scope_condition(condition)), order_by)?
                #(#find_with_related_calls)*
                .all(db)
                .await
                .map_err(|e| DaoError::parse_db_err(e))
        }
    });
    }

    // 生成page_ex_by_condition方法
    if !skip.contains("page_ex_by_condition") {
        generated_members.push(quote! {
        /// # 分页查询记录列表(附带获取关联表的信息)
        ///
        /// 根据提供的查询条件分页查询数据库中的记录列表
        ///
        /// ## 参数
        /// - `condition`: 查询条件
        /// - `order_by`: 排序字段
        /// - `page_num`: 当前页码
        /// - `page_size`: 每页大小
        /// - `db`: 数据库连接，如果未提供则使用全局数据库连接
        ///
        /// ## 返回值
        /// - `Result<(u64,u64,Vec<ModelEx>), DaoError>` - 查询结果封装为Model对象的列表，如果查询成功则返回封装了ModelEx的列表，否则返回错误信息
        pub async fn page_ex_by_condition<C>(
            condition: Condition,
            order_by: &Option<String>,
            mut page_num: U64,
            mut page_size: U64,
            db: &C
        ) -> Result<(U64, U64, Vec<ModelEx>), DaoError>
        where
            C: ConnectionTrait,
        {
            if page_num.value() < 1 {
                page_num = U64(1);
            }
            if page_size.value() < 1 { page_size = U64(1); }
            let paginator = add_order_by(Entity::load().filter(Self::__data_scope_condition(condition)), order_by)?
                #(#find_with_related_calls)*
                .paginate(db, page_size.value());
            let total  = paginator.num_items().await.map_err(DaoError::from)?;
            if total == 0 {
                return Ok((U64(1), U64(0), vec![]));
            }
            let total_pages = total / page_size.value() + if total % page_size.value() > 0 { 1 } else { 0 };
            if page_num.value() > total_pages {
                page_num = U64(total_pages);
            }
            let models = paginator
                .fetch_page(page_num.value() - 1)
                .await
                .map_err(|e| DaoError::parse_db_err(e))?;
            Ok((page_num, U64(total), models))
        }
    });
    }

    // ==================== Bean Searcher 兼容检索方法 ====================

    // 生成search_by_id方法
    if !skip.contains("search_by_id") {
        generated_members.push(quote! {
            /// # 按 ID 检索单条记录
            ///
            /// 在 `id` 条件之上叠加检索参数中的附加条件，返回单条记录
            ///
            /// ## 参数
            /// * `id` - 要查询的记录 ID
            /// * `params` - 检索参数（字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 记录存在时返回 `Some(M)`，不存在返回 `None`；查询失败返回相应的错误信息
            pub async fn search_by_id<C, M>(
                id: U64,
                params: &SearchParams,
                db: &C,
            ) -> Result<Option<M>, DaoError>
            where
                C: ConnectionTrait,
                M: FromQueryResult,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                Entity::find_by_id(id.value() as i64)
                    .filter(Self::__data_scope_condition(condition))
                    .into_model::<M>()
                    .one(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成search_by_condition方法
    if !skip.contains("search_by_condition") {
        generated_members.push(quote! {
            /// # 按检索参数获取单条记录
            ///
            /// 根据检索参数查询数据库中的记录
            ///
            /// ## 参数
            /// * `params` - 检索参数（字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 记录存在时返回 `Some(M)`，不存在返回 `None`；查询失败返回相应的错误信息
            pub async fn search_by_condition<C, M>(
                params: &SearchParams,
                db: &C,
            ) -> Result<Option<M>, DaoError>
            where
                C: ConnectionTrait,
                M: FromQueryResult,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                Entity::find()
                    .filter(Self::__data_scope_condition(condition))
                    .into_model::<M>()
                    .one(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成search_list方法
    if !skip.contains("search_list") {
        generated_members.push(quote! {
            /// # 按检索参数查询记录列表
            ///
            /// 根据检索参数查询数据库中的记录列表，支持排序
            ///
            /// ## 参数
            /// * `params` - 检索参数（字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回查询到的记录列表；查询失败返回相应的错误信息
            pub async fn search_list<C, M>(
                params: &SearchParams,
                db: &C,
            ) -> Result<Vec<M>, DaoError>
            where
                C: ConnectionTrait,
                M: FromQueryResult,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                params
                    .apply_order_by::<Column, _>(Entity::find().filter(Self::__data_scope_condition(condition)))
                    .into_model::<M>()
                    .all(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成search_page方法
    if !skip.contains("search_page") {
        generated_members.push(quote! {
            /// # 按检索参数分页查询记录列表
            ///
            /// 根据检索参数分页查询数据库中的记录列表，支持排序
            ///
            /// ## 参数
            /// * `params` - 检索参数（含分页与排序；字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回 `(页码, 总条数, 记录列表)` 三元组；查询失败返回相应的错误信息
            pub async fn search_page<C, M>(
                params: &SearchParams,
                db: &C,
            ) -> Result<(U64, U64, Vec<M>), DaoError>
            where
                C: ConnectionTrait,
                M: FromQueryResult + Send + Sync,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                let page_num = params.page();
                let page_size = params.size();
                let paginator = params
                    .apply_order_by::<Column, _>(Entity::find().filter(Self::__data_scope_condition(condition)))
                    .into_model::<M>()
                    .paginate(db, page_size.value());
                let total = paginator.num_items().await.map_err(DaoError::from)?;
                if total == 0 {
                    return Ok((U64(1), U64(0), vec![]));
                }
                let total_pages = total / page_size.value()
                    + if total % page_size.value() > 0 { 1 } else { 0 };
                let page_num = if page_num.value() > total_pages {
                    U64(total_pages)
                } else {
                    page_num
                };
                let models = paginator
                    .fetch_page(page_num.value() - 1)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))?;
                Ok((page_num, U64(total), models))
            }
        });
    }

    // 生成 search_values 方法（列筛选「数据库值筛选」取数）
    if !skip.contains("search_values") {
        generated_members.push(quote! {
            /// # 按检索参数查询指定列的去重值
            ///
            /// 列筛选的「数据库值筛选」取数：条件与 `search_page` 同源并叠加数据范围；
            /// 字段白名单由 svc 层按 `QueryDto::VALUE_FILTER_FIELDS` 校验后传入。
            ///
            /// ## 参数
            /// * `params` - 检索参数（沿用列表筛选参数以叠加页面固定范围）
            /// * `field` - 要取值的字段名
            /// * `value_keyword` - 可选的按值搜索关键字
            /// * `limit` - 返回条数上限
            /// * `with_count` - 是否返回每个值的命中行数
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回去重值列表、是否存在空值与是否被截断
            pub async fn search_values<C>(
                params: &SearchParams,
                field: &str,
                value_keyword: Option<&str>,
                limit: u32,
                with_count: bool,
                db: &C,
            ) -> Result<robotech::dao::ColumnValues, DaoError>
            where
                C: ConnectionTrait,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                robotech::dao::query_column_values::<C, Entity>(
                    db,
                    Self::__data_scope_condition(condition),
                    field,
                    value_keyword,
                    limit,
                    with_count,
                )
                .await
            }
        });
    }

    // 生成search_ex_by_id方法
    if !skip.contains("search_ex_by_id") {
        generated_members.push(quote! {
            /// # 按 ID 检索单条记录(附带获取关联表的信息)
            ///
            /// 在 `id` 条件之上叠加检索参数中的附加条件，返回单条记录及其关联数据
            ///
            /// ## 参数
            /// * `id` - 要查询的记录 ID
            /// * `params` - 检索参数（字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 记录存在时返回 `Some(ModelEx)`，不存在返回 `None`；查询失败返回相应的错误信息
            pub async fn search_ex_by_id<C>(
                id: U64,
                params: &SearchParams,
                db: &C,
            ) -> Result<Option<ModelEx>, DaoError>
            where
                C: ConnectionTrait,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                Entity::load()
                    .filter_by_id(id.value() as i64)
                    .filter(Self::__data_scope_condition(condition))
                    #(#find_with_related_calls)*
                    .one(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成search_ex_by_condition方法
    if !skip.contains("search_ex_by_condition") {
        generated_members.push(quote! {
            /// # 按检索参数获取单条记录(附带获取关联表的信息)
            ///
            /// 根据检索参数查询记录及其关联数据
            ///
            /// ## 参数
            /// * `params` - 检索参数（字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 记录存在时返回 `Some(ModelEx)`，不存在返回 `None`；查询失败返回相应的错误信息
            pub async fn search_ex_by_condition<C>(
                params: &SearchParams,
                db: &C,
            ) -> Result<Option<ModelEx>, DaoError>
            where
                C: ConnectionTrait,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                Entity::load()
                    .filter(Self::__data_scope_condition(condition))
                    #(#find_with_related_calls)*
                    .one(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成search_list_ex方法
    if !skip.contains("search_list_ex") {
        generated_members.push(quote! {
            /// # 按检索参数查询记录列表(附带获取关联表的信息)
            ///
            /// 根据检索参数查询记录列表及其关联数据，支持排序
            ///
            /// ## 参数
            /// * `params` - 检索参数（字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回查询到的记录列表；查询失败返回相应的错误信息
            pub async fn search_list_ex<C>(
                params: &SearchParams,
                db: &C,
            ) -> Result<Vec<ModelEx>, DaoError>
            where
                C: ConnectionTrait,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                params
                    .apply_order_by::<Column, _>(Entity::load().filter(Self::__data_scope_condition(condition)))
                    #(#find_with_related_calls)*
                    .all(db)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))
            }
        });
    }

    // 生成search_page_ex方法
    if !skip.contains("search_page_ex") {
        generated_members.push(quote! {
            /// # 按检索参数分页查询记录列表(附带获取关联表的信息)
            ///
            /// 根据检索参数分页查询记录列表及其关联数据，支持排序
            ///
            /// ## 参数
            /// * `params` - 检索参数（含分页与排序；字段条件按 Bean Searcher 规则，全局参数用原生 `_` 前缀）
            /// * `db` - 数据库连接 trait 对象
            ///
            /// ## 返回值
            /// 返回 `(页码, 总条数, 记录列表)` 三元组；查询失败返回相应的错误信息
            pub async fn search_page_ex<C>(
                params: &SearchParams,
                db: &C,
            ) -> Result<(U64, U64, Vec<ModelEx>), DaoError>
            where
                C: ConnectionTrait,
            {
                let condition = build_search_condition(params, Self::LIKE_COLUMNS);
                let page_num = params.page();
                let page_size = params.size();
                let paginator = params
                    .apply_order_by::<Column, _>(Entity::load().filter(Self::__data_scope_condition(condition)))
                    #(#find_with_related_calls)*
                    .paginate(db, page_size.value());
                let total = paginator.num_items().await.map_err(DaoError::from)?;
                if total == 0 {
                    return Ok((U64(1), U64(0), vec![]));
                }
                let total_pages = total / page_size.value()
                    + if total % page_size.value() > 0 { 1 } else { 0 };
                let page_num = if page_num.value() > total_pages {
                    U64(total_pages)
                } else {
                    page_num
                };
                let models = paginator
                    .fetch_page(page_num.value() - 1)
                    .await
                    .map_err(|e| DaoError::parse_db_err(e))?;
                Ok((page_num, U64(total), models))
            }
        });
    }

    let mo_crate_path = mo_crate.as_deref().unwrap_or("crate");
    let mo_crate_token: TokenStream =
        syn::parse_str(mo_crate_path).unwrap_or_else(|_| quote! { crate });

    let expanded = quote! {
        use robotech::dao::{add_order_by, build_search_condition, DaoError, SearchParams};
        use robotech::api::U64;
        use sea_orm::{
            ActiveModelTrait, ActiveValue, Condition, ConnectionTrait, EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter, DeleteResult
        };
        use sea_orm::entity::EntityLoaderTrait;

        use #mo_crate_token::mo::#module::{ActiveModel, Column, Entity, Model, ModelEx};

        #generated_use_linkme

        #generated_unique_keys

        #generated_foreign_keys

        #input

        impl #struct_name {
            #(#generated_members)*
        }
    };

    // 调试：打印完整展开的代码
    // println!("Full expanded code:\n{expanded}");

    TokenStream::from(expanded)
}