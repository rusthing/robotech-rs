//! # 控制器属性宏
//!
//! 实现 `#[ctrl]` 属性宏的代码生成，为以 `Ctrl` 结尾的结构体生成一组带
//! OpenAPI 元数据与日志能力的 axum CRUD 处理器方法。

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use std::collections::HashSet;
use syn::parse::{Parse, ParseStream};
use syn::{bracketed, Ident, ItemStruct, Token};
use wheel_rs::str_utils::{split_camel_case, CamelFormat};

/// `#[ctrl]` 宏参数
pub(crate) struct CtrlArgs {
    /// 需要跳过的的方法名集合
    pub skip: HashSet<String>,
    /// 批量接口的响应 VO（脱敏列表 VO）；未配置时沿用 Vo / ExVo
    pub list_vo: Option<Ident>,
}

impl Parse for CtrlArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut skip = HashSet::new();
        let mut list_vo = None;

        while !input.is_empty() {
            let ident: Ident = input.parse()?;
            match ident.to_string().as_str() {
                "skip" => {
                    let lookahead = input.lookahead1();
                    if lookahead.peek(Token![:]) {
                        let _: Token![:] = input.parse()?;
                    } else if lookahead.peek(Token![=]) {
                        let _: Token![=] = input.parse()?;
                    }

                    let content;
                    bracketed!(content in input);
                    let method_names = content.parse_terminated(Ident::parse, Token![,])?;
                    for method_name in method_names {
                        skip.insert(method_name.to_string());
                    }
                }
                "list_vo" => {
                    let _: Token![=] = input.parse()?;
                    list_vo = Some(input.parse()?);
                }
                unknown => {
                    return Err(syn::Error::new_spanned(
                        ident,
                        format!("Unknown argument: {unknown}"),
                    ));
                }
            }

            if input.is_empty() {
                break;
            }
            let _: Token![,] = input.parse()?;
        }

        Ok(CtrlArgs { skip, list_vo })
    }
}

pub(crate) fn ctrl_macro(args: CtrlArgs, input: ItemStruct) -> TokenStream {
    let CtrlArgs { skip, list_vo } = args;
    let struct_name = &input.ident;

    // 解析结构体的名称，必须是Ctrl结尾，符合大驼峰命名规范
    let struct_name_str = struct_name.to_string();
    if !struct_name_str.ends_with("Ctrl") {
        return syn::Error::new_spanned(struct_name, "Struct name must end with 'Ctrl'")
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
    let entity_name = struct_name_split.join("");
    let module_name = struct_name_split.join("_").to_lowercase();
    let prefix = struct_name_split.remove(0).to_lowercase();
    let module_path = struct_name_split.join("-").to_lowercase();
    let crud_path = format!("/{prefix}/{module_path}");
    let save_path = format!("{crud_path}/save");
    let upsert_path = format!("{crud_path}/upsert");
    let sync_path = format!("{crud_path}/sync");
    let del_by_id_path = format!("{crud_path}/{{id}}");
    let del_by_query_dto_path = crud_path.clone();
    let get_by_id_path = format!("{crud_path}/{{id}}");
    let get_ex_by_id_path = format!("{crud_path}/ex/{{id}}");
    let get_by_query_dto_path = crud_path.clone();
    let count_by_query_dto_path = format!("{crud_path}/count");
    let get_ex_by_query_dto_path = format!("{crud_path}/ex");
    let list_by_query_dto_path = format!("{crud_path}/list");
    let list_ex_by_query_dto_path = format!("{crud_path}/list-ex");
    let page_by_query_dto_path = format!("{crud_path}/page");
    let page_ex_by_query_dto_path = format!("{crud_path}/page-ex");
    let search_root_path = format!("{crud_path}/search");
    let search_by_id_path = format!("{search_root_path}/{{id}}");
    let search_by_condition_path = search_root_path.clone();
    let search_list_path = format!("{search_root_path}/list");
    let search_page_path = format!("{search_root_path}/page");
    let search_values_path = format!("{search_root_path}/values");
    let search_ex_by_id_path = format!("{search_root_path}/ex/{{id}}");
    let search_ex_by_condition_path = format!("{search_root_path}/ex");
    let search_list_ex_path = format!("{search_root_path}/list-ex");
    let search_page_ex_path = format!("{search_root_path}/page-ex");
    let dto_module = format_ident!("{module_name}_dto");
    let svc_name = format_ident!("{}Svc", entity_name);
    let vo_name = format_ident!("{}Vo", entity_name);
    let ex_vo_name = format_ident!("{}ExVo", entity_name);
    // 批量查询的响应类型：默认沿用 Vo；配了 list_vo（脱敏列表 VO）则批量接口全部返回它
    let list_vo_name = list_vo.clone().unwrap_or_else(|| vo_name.clone());
    // ex 批量默认仍是 ExVo（带关联字段）；只有配了 list_vo 才替换成它，
    // 与 svc 宏保持同一规则，否则两个宏生成的类型对不上
    let ex_list_vo_name = list_vo
        .clone()
        .unwrap_or_else(|| ex_vo_name.clone());
    // 配了 list_vo 才额外引入它；放进 {vo, ex_vo} 列表会在未配置时与 vo 重名（E0252）
    let list_vo_import = if list_vo.is_some() {
        quote! { #[allow(unused_imports)] use crate::vo::#list_vo_name; }
    } else {
        quote! {}
    };
    let add_dto_name = format_ident!("{}AddDto", entity_name);
    let modify_dto_name = format_ident!("{}ModifyDto", entity_name);
    let save_dto_name = format_ident!("{}SaveDto", entity_name);
    let sync_dto_name = format_ident!("{}SyncDto", entity_name);
    let query_dto_name = format_ident!("{}QueryDto", entity_name);

    let mut generated_methods = Vec::new();

    // 生成add方法
    if !skip.contains("add") {
        generated_methods.push(quote! {
        /// # 添加新的记录
        ///
        /// 该接口用于添加一个新的记录
        ///
        /// ## 请求体
        /// * `AddDto` - 包含记录信息的结构体
        ///
        /// ## 请求头
        /// * `USER_ID_HEADER_NAME` - 当前用户ID，必需项，类型为u64
        ///
        /// ## 返回值
        /// * 成功时返回添加后的信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        ///
        /// ## 错误处理
        /// * 当缺少必要参数时，返回`ValidationError`错误
        /// * 当参数格式不正确时，返回`ValidationError`错误
        /// * 其他业务逻辑错误将按相应规则处理
        #[utoipa::path(
            post,
            path = #crud_path,
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn add(
            headers: HeaderMap,
            Json(mut dto): Json<#add_dto_name>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            // 从header中解析当前用户ID，如果没有或解析失败则抛出ValidationError
            dto._current_user_id = get_current_user_id(&headers)?;
            // 从header中解析当前时间戳（可选），未提供时由dao层自动填充
            if let ::core::option::Option::Some(ms) = get_current_ms(&headers)? {
                dto._current_ms = ::core::option::Option::Some(ms);
            }

            let result = #svc_name::add::<DatabaseTransaction>(dto, None).await?;
            Ok(Json(result))
        }
    });
    }

    // 生成modify方法
    if !skip.contains("modify") {
        generated_methods.push(quote! {
        /// # 修改记录的信息
        ///
        /// 该接口用于修改一个已存在记录的信息
        ///
        /// ## 请求体
        /// * `ModifyDto` - 包含待修改记录信息的结构体
        ///
        /// ## 请求头
        /// * `USER_ID_HEADER_NAME` - 当前用户ID，必需项，类型为u64
        ///
        /// ## 返回值
        /// * 成功时返回修改后的信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        ///
        /// ## 错误处理
        /// * 当缺少必要参数时，返回`ValidationError`错误
        /// * 当参数格式不正确时，返回`ValidationError`错误
        /// * 其他业务逻辑错误将按相应规则处理
        #[utoipa::path(
            put,
            path = #crud_path,
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn modify(
            headers: HeaderMap,
            Json(mut dto): Json<#modify_dto_name>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            // 从header中解析当前用户ID，如果没有或解析失败则抛出ValidationError
            dto._current_user_id = get_current_user_id(&headers)?;
            // 从header中解析当前时间戳（可选），未提供时由dao层自动填充
            if let ::core::option::Option::Some(ms) = get_current_ms(&headers)? {
                dto._current_ms = ::core::option::Option::Some(ms);
            }

            let result = #svc_name::modify::<DatabaseTransaction>(dto, None).await?;
            Ok(Json(result))
        }
    });
    }

    // 生成save方法
    if !skip.contains("save") {
        generated_methods.push(quote! {
        /// # 保存记录的信息
        ///
        /// 该接口用于保存记录的信息，如果记录不存在则创建新记录，如果记录已存在则更新记录
        ///
        /// ## 请求体
        /// * `SaveDto` - 包含记录信息的结构体
        ///
        /// ## 请求头
        /// * `USER_ID_HEADER_NAME` - 当前用户ID，必需项，类型为u64
        ///
        /// ## 返回值
        /// * 成功时返回保存后的信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        ///
        /// ## 错误处理
        /// * 当缺少必要参数时，返回`ValidationError`错误
        /// * 当参数格式不正确时，返回`ValidationError`错误
        /// * 其他业务逻辑错误将按相应规则处理
        #[utoipa::path(
            post,
            path = #save_path,
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn save(
            headers: HeaderMap,
            Json(mut dto): Json<#save_dto_name>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            // 从header中解析当前用户ID，如果没有或解析失败则抛出ValidationError
            dto._current_user_id = get_current_user_id(&headers)?;
            // 从header中解析当前时间戳（可选），未提供时由dao层自动填充
            if let ::core::option::Option::Some(ms) = get_current_ms(&headers)? {
                dto._current_ms = ::core::option::Option::Some(ms);
            }

            let result = #svc_name::save::<DatabaseTransaction>(dto, None).await?;
            Ok(Json(result))
        }
    });
    }

    // 生成upsert方法
    if !skip.contains("upsert") {
        generated_methods.push(quote! {
        /// # 保存记录的信息（更新没命中就插入）
        ///
        /// 与 `save` 的区别只有一处：传了 id 但该 id 的记录不存在时，`save` 返回
        /// 「未更新数据」，本接口直接按该 id 建一条新记录。
        ///
        /// ## 请求体
        /// * `SaveDto` - 包含记录信息的结构体（id 可传可不传）
        ///
        /// ## 请求头
        /// * `USER_ID_HEADER_NAME` - 当前用户ID，必需项，类型为u64
        ///
        /// ## 返回值
        /// * 成功时返回落库后的信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        ///
        /// ## 错误处理
        /// * 当缺少必要参数时，返回`ValidationError`错误
        /// * 当参数格式不正确时，返回`ValidationError`错误
        /// * 唯一键/外键冲突等失败照常返回（不会因为「更新没命中」而被插入掩盖）
        #[utoipa::path(
            post,
            path = #upsert_path,
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn upsert(
            headers: HeaderMap,
            Json(mut dto): Json<#save_dto_name>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            // 从header中解析当前用户ID，如果没有或解析失败则抛出ValidationError
            dto._current_user_id = get_current_user_id(&headers)?;
            // 从header中解析当前时间戳（可选），未提供时由dao层自动填充
            if let ::core::option::Option::Some(ms) = get_current_ms(&headers)? {
                dto._current_ms = ::core::option::Option::Some(ms);
            }

            let result = #svc_name::upsert::<DatabaseTransaction>(dto, None).await?;
            Ok(Json(result))
        }
    });
    }

    // 生成sync方法
    if !skip.contains("sync") {
        generated_methods.push(quote! {
        /// # 单向同步（多源同步：不存在则插入，存在则按版本门槛更新）
        ///
        /// 与 `upsert` 不同：本接口的审计字段全部来自请求体（源端的 `createrId` /
        /// `createMs` / `updaterId` / `updateMs`），不取本地请求头。id 不存在时插入
        /// （首次复制），存在时要求传入的 `updateMs` 严格大于存储值才真正写入；
        /// 否则（本地更新或版本相同）影响 0 行、按成功返回，不会把新数据覆盖成旧数据。
        ///
        /// ## 请求体
        /// * `SyncDto` - id + 业务字段 + 必填 `createrId` / `createMs` /
        ///   `updaterId` / `updateMs`（版本号）
        ///
        /// ## 返回值
        /// * 成功时返回受影响行数（1=已插入/已应用，0=被版本门槛拦下），两者都算成功
        /// * 唯一键/外键冲突等失败照常返回
        #[utoipa::path(
            post,
            path = #sync_path,
            responses((status = OK, body = Ro<u64>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn sync(
            Json(dto): Json<#sync_dto_name>,
        ) -> Result<Json<Ro<u64>>, CtrlError> {
            // 审计字段（createrId/createMs/updaterId/updateMs）全部来自请求体，不取请求头
            let result = #svc_name::sync::<DatabaseTransaction>(dto, None).await?;
            Ok(Json(result))
        }
    });
    }

    // 生成del_by_id方法
    if !skip.contains("del_by_id") {
        generated_methods.push(quote! {
        /// # 删除记录
        ///
        /// 该接口用于删除一个已存在的记录
        ///
        /// ## 请求参数
        /// * `id` - 待删除记录的唯一标识符，类型为U64
        ///
        /// ## 错误处理
        /// * 当缺少参数`id`时，返回`ValidationError`错误
        /// * 当参数`id`格式不正确时，返回`ValidationError`错误
        /// * 当根据ID找不到对应记录时，返回相应的错误信息
        #[utoipa::path(
            delete,
            path = #del_by_id_path,
            params(
                ("id" = U64, Path, description = "记录的唯一标识符")
            ),
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn del_by_id(
            Path(id): Path<U64>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            let ro = #svc_name::del_by_id::<DatabaseTransaction>(id, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成del_by_query_dto方法
    if !skip.contains("del_by_query_dto") {
        generated_methods.push(quote! {
        /// # 根据查询条件删除记录
        ///
        /// 该接口用于根据查询条件删除一个或多个已存在的记录
        ///
        /// ## 请求体
        /// * `DelByQueryDto` - 封装查询条件的结构体
        ///
        /// ## 错误处理
        /// * 当缺少必要参数时，返回`ValidationError`错误
        /// * 当参数格式不正确时，返回`ValidationError`错误
        /// * 当根据查询条件找不到对应记录时，返回相应的错误信息
        #[utoipa::path(
            post,
            path = #del_by_query_dto_path,
            params(#query_dto_name),
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn del_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<()>>, CtrlError> {
            let ro = #svc_name::del_by_query_dto::<DatabaseTransaction>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成get_by_id方法
    if !skip.contains("get_by_id") {
        generated_methods.push(quote! {
        /// # 根据ID获取记录的信息
        ///
        /// 该接口通过查询参数中的ID获取对应记录的详细信息
        ///
        /// ## 查询参数
        /// * `id` - 记录的唯一标识符，类型为U64
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        ///
        /// ## 错误处理
        /// * 当缺少参数`id`时，返回`ValidationError`错误
        /// * 当参数`id`格式不正确时，返回`ValidationError`错误
        /// * 当根据ID找不到对应记录时，返回相应的错误信息
        #[utoipa::path(
            get,
            path = #get_by_id_path,
            params(
                ("id" = U64, Path, description = "记录的唯一标识符")
            ),
            responses(
                (status = OK, body = Ro<#vo_name>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn get_by_id(Path(id): Path<U64>) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            let ro = #svc_name::get_by_id::<DatabaseConnection>(id, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成get_by_query_dto方法
    if !skip.contains("get_by_query_dto") {
        generated_methods.push(quote! {
        /// # 根据查询参数获取记录的信息
        ///
        /// 该接口通过查询参数获取对应记录的详细信息
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #get_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<#vo_name>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn get_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            let ro = #svc_name::get_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成count_by_query_dto方法
    if !skip.contains("count_by_query_dto") {
        generated_methods.push(quote! {
        /// # 根据条件统计记录数量
        ///
        /// 该接口用于按与列表一致的查询条件统计符合条件的记录总数，响应体
        /// `extra` 为数量（U64，JSON 中是字符串）。
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体（分页与排序字段被忽略）
        ///
        /// ## 返回值
        /// * 成功时返回记录数的 JSON 格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #count_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<U64>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn count_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<U64>>, CtrlError> {
            let ro = #svc_name::count_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成list_by_query_dto方法
    if !skip.contains("list_by_query_dto") {
        generated_methods.push(quote! {
        /// # 查询记录列表
        ///
        /// 该接口通过查询参数获取对应记录列表的详细信息
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #list_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<Vec<#list_vo_name>>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn list_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<Vec<#list_vo_name>>>, CtrlError> {
            let ro = #svc_name::list_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成page_by_query_dto方法
    if !skip.contains("page_by_query_dto") {
        generated_methods.push(quote! {
        /// # 查询记录列表
        ///
        /// 该接口通过查询参数获取对应记录列表的详细信息
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #page_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<PageRx<#list_vo_name>>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn page_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<PageRx<#list_vo_name>>>, CtrlError> {
            let ro = #svc_name::page_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成get_ex_by_id方法
    if !skip.contains("get_ex_by_id") {
        generated_methods.push(quote! {
        /// # 根据ID获取记录的信息(附带获取关联表的信息)
        ///
        /// 该接口通过查询参数中的ID获取对应记录的详细信息
        ///
        /// ## 查询参数
        /// * `id` - 记录的唯一标识符，类型为U64
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        ///
        /// ## 错误处理
        /// * 当缺少参数`id`时，返回`ValidationError`错误
        /// * 当参数`id`格式不正确时，返回`ValidationError`错误
        /// * 当根据ID找不到对应记录时，返回相应的错误信息
        #[utoipa::path(
            get,
            path = #get_ex_by_id_path,
            params(
                ("id" = U64, Path, description = "记录的唯一标识符")
            ),
            responses(
                (status = OK, body = Ro<#ex_vo_name>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn get_ex_by_id(Path(id): Path<U64>) -> Result<Json<Ro<#ex_vo_name>>, CtrlError> {
            let ro = #svc_name::get_ex_by_id::<DatabaseConnection>(id, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成get_ex_by_query_dto方法
    if !skip.contains("get_ex_by_query_dto") {
        generated_methods.push(quote! {
        /// # 根据查询参数获取记录的信息(附带获取关联表的信息)
        ///
        /// 该接口通过查询参数获取对应记录的详细信息
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #get_ex_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<#ex_vo_name>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn get_ex_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<#ex_vo_name>>, CtrlError> {
            let ro = #svc_name::get_ex_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生list_ex_by_query_dto方法
    if !skip.contains("list_ex_by_query_dto") {
        generated_methods.push(quote! {
        /// # 查询记录列表(附带获取关联表的信息)
        ///
        /// 该接口通过查询参数获取对应记录列表的详细信息
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #list_ex_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<Vec<#ex_list_vo_name>>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn list_ex_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<Vec<#ex_list_vo_name>>>, CtrlError> {
            let ro = #svc_name::list_ex_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生page_ex_by_query_dto方法
    if !skip.contains("page_ex_by_query_dto") {
        generated_methods.push(quote! {
        /// # 查询记录列表(附带获取关联表的信息)
        ///
        /// 该接口通过查询参数获取对应记录列表的详细信息
        ///
        /// ## 查询参数
        /// * `QueryDto` - 包含查询条件的结构体
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息的JSON格式数据
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #page_ex_by_query_dto_path,
            params(#query_dto_name),
            responses(
                (status = OK, body = Ro<PageRx<#ex_list_vo_name>>)
            )
        )]
        #[debug_handler]
        #[log_call]
        pub async fn page_ex_by_query_dto(Query(dto): Query<#query_dto_name>) -> Result<Json<Ro<PageRx<#ex_list_vo_name>>>, CtrlError> {
            let ro = #svc_name::page_ex_by_query_dto::<DatabaseConnection>(dto, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // ==================== Bean Searcher 兼容检索接口 ====================

    // 生成search_by_id方法
    if !skip.contains("search_by_id") {
        generated_methods.push(quote! {
        /// # 按 ID 检索单条记录
        ///
        /// 在 `id` 条件之上叠加查询串中的附加检索条件，返回单条记录
        ///
        /// ## 请求参数
        /// * `id` - 记录的唯一标识符，类型为U64
        /// * 其余查询串参数按「字段条件」规则解析（如 `name=Jack&age-op=gt&age=20`），全局参数用原生 `_` 前缀
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息，记录不存在时 `extra` 为 `None`
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_by_id_path,
            params(
                ("id" = U64, Path, description = "记录的唯一标识符")
            ),
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_by_id(
            Path(id): Path<U64>,
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_by_id::<DatabaseConnection>(id, params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_by_condition方法
    if !skip.contains("search_by_condition") {
        generated_methods.push(quote! {
        /// # 按检索参数获取单条记录
        ///
        /// 根据查询串中的检索条件获取对应记录的详细信息
        ///
        /// ## 查询参数
        /// 字段条件按 Bean Searcher 规则解析，例如 `name=Jack&age-op=gt&age=20`
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息，记录不存在时 `extra` 为 `None`
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_by_condition_path,
            responses((status = OK, body = Ro<#vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_by_condition(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<#vo_name>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_by_condition::<DatabaseConnection>(params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_list方法
    if !skip.contains("search_list") {
        generated_methods.push(quote! {
        /// # 按检索参数查询记录列表
        ///
        /// 根据查询串中的检索条件查询记录列表，支持排序
        ///
        /// ## 查询参数
        /// 字段条件按 Bean Searcher 规则解析，全局参数用 robotech 原生 `_` 前缀，
        /// 例如 `age-op=ge&age=20&_orderBy=age:desc`
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录列表
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_list_path,
            responses((status = OK, body = Ro<Vec<#list_vo_name>>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_list(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<Vec<#list_vo_name>>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_list::<DatabaseConnection>(params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_page方法
    if !skip.contains("search_page") {
        generated_methods.push(quote! {
        /// # 按检索参数分页查询记录列表
        ///
        /// 根据查询串中的检索条件分页查询记录列表，支持排序
        ///
        /// ## 查询参数
        /// 字段条件按 Bean Searcher 规则解析，全局参数用 robotech 原生 `_` 前缀，
        /// 例如 `age-op=ge&age=20&_orderBy=age:desc&_page=1&_size=10`
        ///
        /// ## 返回值
        /// * 成功时返回分页结果（页码、总条数、记录列表）
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_page_path,
            responses((status = OK, body = Ro<PageRx<#list_vo_name>>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_page(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<PageRx<#list_vo_name>>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_page::<DatabaseConnection>(params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成 search_values 方法（列筛选「数据库值筛选」取数）
    if !skip.contains("search_values") {
        generated_methods.push(quote! {
        /// # 按检索参数查询指定列的去重值（列筛选的「数据库值筛选」）
        ///
        /// 条件与 `search/page` 同源并自动叠加数据范围；只允许 DTO 标注 `@values`
        /// 的字段，其余字段返回参数校验错误。前端拿到值列表后勾选多值，仍按
        /// `字段=值` / `字段-op=il&字段-0…N` 下发回 `search/page`。
        ///
        /// ## 查询参数
        /// * `_field` - 必填，要取值的字段（须在 `QueryDto::VALUE_FILTER_FIELDS` 白名单内）
        /// * `_value` - 可选，按值关键字包含搜索（忽略大小写）
        /// * `_limit` - 可选，返回条数上限，默认 50，最大 200
        /// * `_withCount` - 可选，`1` / `true` 时返回每个值的命中行数
        /// * 其余参数与 `search/page` 同口径，用于叠加页面固定范围；`_` 前缀参数不参与条件构建
        ///
        /// ## 返回值
        /// * 成功时 `extra` 为 `{ field, values: [{value, count?}], hasEmpty, truncated }`
        /// * 字段未开放数据库值筛选时返回参数校验错误（HTTP 400）
        #[utoipa::path(
            get,
            path = #search_values_path,
            params(
                ("_field" = String, Query, description = "要取值的字段，须为 DTO 标注 @values 的字段"),
                ("_value" = Option<String>, Query, description = "按值关键字搜索（包含匹配，忽略大小写）"),
                ("_limit" = Option<u32>, Query, description = "返回条数上限，默认 50，最大 200"),
                ("_withCount" = Option<String>, Query, description = "是否返回每个值的命中行数：1 / true 开启"),
            ),
            responses((status = OK, body = Ro<robotech::dao::ColumnValues>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_values(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<robotech::dao::ColumnValues>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let field = query.get("_field").map(|value| value.trim()).unwrap_or_default();
            let value_keyword = query.get("_value").map(|value| value.trim()).filter(|value| !value.is_empty());
            let limit = query
                .get("_limit")
                .and_then(|value| value.trim().parse::<u32>().ok())
                .unwrap_or(robotech::dao::COLUMN_VALUES_DEFAULT_LIMIT);
            let with_count = query.get("_withCount").is_some_and(|value| {
                matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true")
            });
            let ro = #svc_name::search_values::<DatabaseConnection>(
                params,
                field,
                value_keyword,
                limit,
                with_count,
                None,
            )
            .await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_ex_by_id方法
    if !skip.contains("search_ex_by_id") {
        generated_methods.push(quote! {
        /// # 按 ID 检索单条记录(附带获取关联表的信息)
        ///
        /// 在 `id` 条件之上叠加查询串中的附加检索条件，返回单条记录及其关联数据
        ///
        /// ## 请求参数
        /// * `id` - 记录的唯一标识符，类型为U64
        /// * 其余查询串参数按「字段条件」规则解析，全局参数用原生 `_` 前缀
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息，记录不存在时 `extra` 为 `None`
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_ex_by_id_path,
            params(
                ("id" = U64, Path, description = "记录的唯一标识符")
            ),
            responses((status = OK, body = Ro<#ex_vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_ex_by_id(
            Path(id): Path<U64>,
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<#ex_vo_name>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_ex_by_id::<DatabaseConnection>(id, params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_ex_by_condition方法
    if !skip.contains("search_ex_by_condition") {
        generated_methods.push(quote! {
        /// # 按检索参数获取单条记录(附带获取关联表的信息)
        ///
        /// 根据查询串中的检索条件获取对应记录及其关联数据
        ///
        /// ## 查询参数
        /// 字段条件按 Bean Searcher 规则解析，全局参数用 robotech 原生 `_` 前缀
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录信息，记录不存在时 `extra` 为 `None`
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_ex_by_condition_path,
            responses((status = OK, body = Ro<#ex_vo_name>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_ex_by_condition(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<#ex_vo_name>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_ex_by_condition::<DatabaseConnection>(params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_list_ex方法
    if !skip.contains("search_list_ex") {
        generated_methods.push(quote! {
        /// # 按检索参数查询记录列表(附带获取关联表的信息)
        ///
        /// 根据查询串中的检索条件查询记录列表及其关联数据，支持排序
        ///
        /// ## 查询参数
        /// 字段条件按 Bean Searcher 规则解析，全局参数用 robotech 原生 `_` 前缀
        ///
        /// ## 返回值
        /// * 成功时返回对应的记录列表
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_list_ex_path,
            responses((status = OK, body = Ro<Vec<#ex_list_vo_name>>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_list_ex(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<Vec<#ex_list_vo_name>>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_list_ex::<DatabaseConnection>(params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    // 生成search_page_ex方法
    if !skip.contains("search_page_ex") {
        generated_methods.push(quote! {
        /// # 按检索参数分页查询记录列表(附带获取关联表的信息)
        ///
        /// 根据查询串中的检索条件分页查询记录列表及其关联数据，支持排序
        ///
        /// ## 查询参数
        /// 字段条件按 Bean Searcher 规则解析，全局参数用 robotech 原生 `_` 前缀
        ///
        /// ## 返回值
        /// * 成功时返回分页结果（页码、总条数、记录列表）
        /// * 失败时返回相应的错误信息
        #[utoipa::path(
            get,
            path = #search_page_ex_path,
            responses((status = OK, body = Ro<PageRx<#ex_list_vo_name>>))
        )]
        #[debug_handler]
        #[log_call]
        pub async fn search_page_ex(
            Query(query): Query<HashMap<String, String>>,
        ) -> Result<Json<Ro<PageRx<#ex_list_vo_name>>>, CtrlError> {
            let params = SearchParams::from_query(&query);
            let ro = #svc_name::search_page_ex::<DatabaseConnection>(params, None).await?;
            Ok(Json(ro))
        }
    });
    }

    let expanded = quote! {
        use axum::debug_handler;
        use axum::extract::{Path, Query};
        use axum::http::HeaderMap;
        use axum::response::Json;
        use robotech::macros::log_call;
        use robotech::api::Ro;
        use robotech::api::rx::PageRx;
        use robotech::api::U64;
        use robotech::dao::SearchParams;
        use robotech::web::ctrl_utils::{get_current_ms, get_current_user_id};
        use robotech::web::CtrlError;
        use sea_orm::{DatabaseConnection, DatabaseTransaction};
        use std::collections::HashMap;
        use validator::Validate;

        use crate::dto::#dto_module::*;
        use crate::svc::#svc_name;
        use crate::vo::{#vo_name, #ex_vo_name};
        #list_vo_import

        #(#generated_methods)*
    };

    // 调试：打印完整展开的代码
    // println!("Full expanded code:\n{expanded}");

    TokenStream::from(expanded)
}