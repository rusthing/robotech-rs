//! # 路由属性宏
//!
//! 实现 `#[router]` 属性宏的参数解析与代码生成，生成 `build_router` 函数并
//! 注册到全局路由切片，支持 `crud` 与自定义 `routes` 参数。

use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{ItemStruct, Token, bracketed, parenthesized};
use wheel_rs::str_utils::{CamelFormat, split_camel_case};

/// Routes字段配置项
///
/// 解析成结构化的 `(路径, 方法, handler)`，而不是只留一段 token：
/// 路由模板清单要和方法一起产出，靠字符串反解析 token 容易把 `get` / `post`
/// 的边界判错。这里解析的语法与 `.route(path, method(handler))` 完全一致。
#[derive(Debug)]
struct RoutesArgs {
    path: syn::LitStr,
    method: Ident,
    handler: TokenStream,
}

impl Parse for RoutesArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // 外层是一个元组：`("路径", method(handler))`
        let tuple;
        parenthesized!(tuple in input);
        let path: syn::LitStr = tuple.parse()?;
        tuple.parse::<Token![,]>()?;
        let method: Ident = tuple.parse()?;
        let handler_content;
        parenthesized!(handler_content in tuple);
        let handler: TokenStream = handler_content.parse()?;

        Ok(Self {
            path,
            method,
            handler,
        })
    }
}

/// router方法生成宏参数解析
#[derive(Debug, Default)]
pub(crate) struct RouterArgs {
    crud: bool,
    routes: Vec<RoutesArgs>,
}

impl Parse for RouterArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.is_empty() {
            return Ok(RouterArgs::default());
        }

        let mut result = RouterArgs::default();
        while !input.is_empty() {
            let ident: Ident = input.parse()?;
            match ident.to_string().to_lowercase().as_str() {
                "crud" => {
                    result.crud = true;
                }
                "routes" => {
                    // 解析 routes 后面的数组，数组元素是元组 (path, handler)
                    let content;
                    // 解开方括号
                    bracketed!(content in input);
                    // 解析逗号分隔的列表
                    let parsed_args = content.parse_terminated(RoutesArgs::parse, Token![,])?;
                    result.routes = parsed_args.into_iter().collect();
                }
                _ => {
                    return Err(syn::Error::new_spanned(
                        ident,
                        "Invalid argument, please check the parameter",
                    ));
                }
            }
            if let Err(_) = input.parse::<Token![,]>() {
                break;
            }
        }

        Ok(result)
    }
}

pub(crate) fn router_macro(args: RouterArgs, input: ItemStruct) -> TokenStream {
    let struct_name = &input.ident;

    // 解析结构体的名称，必须是Router结尾，符合大驼峰命名规范
    let struct_name_str = struct_name.to_string();
    if !struct_name_str.ends_with("Router") {
        return syn::Error::new_spanned(struct_name, "Struct name must end with 'Router'")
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
    let ctrl_module = format_ident!("{module_name}_ctrl");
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
    let search_ex_by_id_path = format!("{search_root_path}/ex/{{id}}");
    let search_ex_by_condition_path = format!("{search_root_path}/ex");
    let search_list_ex_path = format!("{search_root_path}/list-ex");
    let search_page_ex_path = format!("{search_root_path}/page-ex");
    let mut routes = vec![];
    // (HTTP 方法, 路径模板) 与 `.route(...)` 一一对应，供权限点对账使用。
    // 必须和真实注册走同一份数据，不能事后从生成代码里再反解。
    let mut templates: Vec<(String, String)> = vec![];

    for route_args in &args.routes {
        let path = &route_args.path;
        let method = &route_args.method;
        let handler = &route_args.handler;
        routes.push(quote! {#path, #method(#handler)});
        templates.push((method.to_string().to_uppercase(), path.value()));
    }

    if args.crud {
        let mut crud_route = |method: &str, path: &str, handler: Ident| {
            let method_ident = format_ident!("{}", method.to_lowercase());
            routes.push(quote! {#path, #method_ident(#handler)});
            templates.push((method.to_uppercase(), path.to_string()));
        };
        crud_route("post", &crud_path, format_ident!("add"));
        crud_route("put", &crud_path, format_ident!("modify"));
        crud_route("post", &save_path, format_ident!("save"));
        crud_route("post", &upsert_path, format_ident!("upsert"));
        crud_route("post", &sync_path, format_ident!("sync"));
        crud_route("delete", &del_by_id_path, format_ident!("del_by_id"));
        crud_route(
            "delete",
            &del_by_query_dto_path,
            format_ident!("del_by_query_dto"),
        );
        crud_route(
            "get",
            &get_by_query_dto_path,
            format_ident!("get_by_query_dto"),
        );
        crud_route(
            "get",
            &count_by_query_dto_path,
            format_ident!("count_by_query_dto"),
        );
        crud_route(
            "get",
            &get_ex_by_query_dto_path,
            format_ident!("get_ex_by_query_dto"),
        );
        crud_route(
            "get",
            &list_by_query_dto_path,
            format_ident!("list_by_query_dto"),
        );
        crud_route(
            "get",
            &list_ex_by_query_dto_path,
            format_ident!("list_ex_by_query_dto"),
        );
        crud_route(
            "get",
            &page_by_query_dto_path,
            format_ident!("page_by_query_dto"),
        );
        crud_route(
            "get",
            &page_ex_by_query_dto_path,
            format_ident!("page_ex_by_query_dto"),
        );
        crud_route("get", &get_by_id_path, format_ident!("get_by_id"));
        crud_route("get", &get_ex_by_id_path, format_ident!("get_ex_by_id"));
        // Bean Searcher 兼容检索路由（静态路径在前，`{id}` 路径在后）
        crud_route(
            "get",
            &search_by_condition_path,
            format_ident!("search_by_condition"),
        );
        crud_route(
            "get",
            &search_ex_by_condition_path,
            format_ident!("search_ex_by_condition"),
        );
        crud_route(
            "get",
            &search_ex_by_id_path,
            format_ident!("search_ex_by_id"),
        );
        crud_route("get", &search_list_path, format_ident!("search_list"));
        crud_route("get", &search_list_ex_path, format_ident!("search_list_ex"));
        crud_route("get", &search_page_path, format_ident!("search_page"));
        crud_route("get", &search_page_ex_path, format_ident!("search_page_ex"));
        crud_route("get", &search_by_id_path, format_ident!("search_by_id"));
    }

    // 常量名按路由结构体名派生，一个模块里通常只有一棵路由树，不会撞名。
    let const_prefix = struct_name_split.join("_").to_uppercase();
    let templates_const = format_ident!("{}_ROUTE_TEMPLATES", const_prefix);
    let templates_entry = format_ident!("{}_ROUTE_TEMPLATE_ENTRY", const_prefix);
    let template_methods = templates.iter().map(|(method, _)| method);
    let template_paths = templates.iter().map(|(_, path)| path);

    let expanded = quote! {
        use crate::web::ctrl::#ctrl_module::*;
        use axum::{
            routing::{delete, get, post, put},
            Router,
        };
        use linkme::distributed_slice;
        use robotech::web::ROUTER_SLICE;

        /// 本路由树注册的全部 `(HTTP 方法, 服务内路径模板)`。
        ///
        /// 由 `#[router]` 宏与 `.route(...)` 同源生成，供权限点注册/对账使用。
        pub const #templates_const: &[(&str, &str)] = &[
            #((#template_methods, #template_paths)),*
        ];

        #[distributed_slice(robotech::web::ROUTE_TEMPLATE_SLICE)]
        static #templates_entry: fn() -> &'static [(&'static str, &'static str)] =
            || #templates_const;

        #[distributed_slice(ROUTER_SLICE)]
        static BUILD_ROUTER_FN: fn() -> Router = build_router;

        fn build_router() -> Router {
            Router::new()
            #(.route(#routes))*
        }
    };

    // 调试：打印完整展开的代码
    // println!("Full expanded code:\n{expanded}");

    TokenStream::from(expanded)
}
