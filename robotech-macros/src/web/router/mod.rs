//! # 路由属性宏
//!
//! 实现 `#[router]` 属性宏的参数解析与代码生成，生成 `build_router` 函数并
//! 注册到全局路由切片，支持 `crud` 与自定义 `routes` 参数。

use proc_macro2::{Delimiter, Ident, TokenStream, TokenTree};
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::{ItemStruct, Token, bracketed, parenthesized};
use wheel_rs::str_utils::{CamelFormat, split_camel_case};

/// Routes字段配置项
///
/// 解析成结构化的 `(路径, 方法, handler, 链式调用)`，而不是只留一段 token：
/// 路由模板清单要和方法一起产出，靠字符串反解析 token 容易把 `get` / `post`
/// 的边界判错。解析的语法与 `Router::route(path, method(handler).layer(...))`
/// 一致；只允许 `layer` / `route_layer` / `with_state` 这类**不改变 HTTP 方法集合**
/// 的链式调用，避免模板清单少登记方法。
#[derive(Debug)]
struct RoutesArgs {
    path: syn::LitStr,
    method: Ident,
    handler: TokenStream,
    modifiers: TokenStream,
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
        // 消费 `handler)` 之后、元组右括号之前的全部 token：
        // axum 的 MethodRouter 支持 `.layer(...)` / `.with_state(...)`，这些调用
        // 必须原样带进 `.route(...)`，否则上传体积限制之类的设置会静默丢失。
        let modifiers: TokenStream = tuple.parse()?;
        validate_modifiers(&modifiers)?;

        Ok(Self {
            path,
            method,
            handler,
            modifiers,
        })
    }
}

/// # 校验 handler 之后的链式调用
///
/// 只接受 `.layer(...)` / `.route_layer(...)` / `.with_state(...)`。这些调用
/// 作用在 `MethodRouter` 上，不会新增或删除 HTTP 方法，模板清单只登记主方法
/// 仍然准确。`.put(...)` / `.get(...)` 这类会改变方法集合的链接一律拒绝，
/// 要求调用方拆成两条路由——否则权限点对账会漏掉第二个方法。
fn validate_modifiers(modifiers: &TokenStream) -> syn::Result<()> {
    const ALLOWED: &str =
        "自定义路由只支持 `.layer(...)` / `.route_layer(...)` / `.with_state(...)`";

    let mut iter = modifiers.clone().into_iter();
    while let Some(token) = iter.next() {
        let dot = match token {
            TokenTree::Punct(p) if p.as_char() == '.' => p,
            other => return Err(syn::Error::new_spanned(other, ALLOWED)),
        };
        let name = match iter.next() {
            Some(TokenTree::Ident(i)) => i,
            None => return Err(syn::Error::new_spanned(dot, ALLOWED)),
            Some(other) => return Err(syn::Error::new_spanned(other, ALLOWED)),
        };
        if !matches!(
            name.to_string().as_str(),
            "layer" | "route_layer" | "with_state"
        ) {
            return Err(syn::Error::new_spanned(
                name,
                "链接 HTTP 方法（如 `.put(...)`）会改变路由模板清单，请拆成两条路由",
            ));
        }
        match iter.next() {
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {}
            _ => return Err(syn::Error::new_spanned(name, "链式调用必须带括号参数")),
        }
    }
    Ok(())
}

/// router方法生成宏参数解析
#[derive(Debug, Default)]
pub(crate) struct RouterArgs {
    crud: bool,
    routes: Vec<RoutesArgs>,
    /// 权限主体（中文），例如 `#[router(crud, subject = "任务计划")]`
    subject: Option<String>,
    /// 权限点归属分组的全路径；未声明时为空串，由 adm 按 `module` 查目录
    group: Option<String>,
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
                "subject" => {
                    input.parse::<Token![=]>()?;
                    let subject: syn::LitStr = input.parse()?;
                    result.subject = Some(subject.value());
                }
                "group" => {
                    input.parse::<Token![=]>()?;
                    let group: syn::LitStr = input.parse()?;
                    result.group = Some(group.value());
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

/// 从 HTTP 方法 + 路径推导操作类型 code 与中文名（与 adm 权限分组口径一致）。
fn op_type_for(method: &str, path: &str) -> (&'static str, &'static str) {
    match method {
        "DELETE" => ("del", "删除"),
        "PUT" => ("modify", "修改"),
        "POST" if path.ends_with("/sync") => ("sync", "同步"),
        "POST" => ("add", "新增"),
        _ => ("query", "查询"),
    }
}

/// 按字符数截断，避免中文权限名超过 adm 的 50 字符限制。
fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

pub(crate) fn router_macro(args: RouterArgs, input: ItemStruct) -> TokenStream {    let struct_name = &input.ident;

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
        let modifiers = &route_args.modifiers;
        // `.layer(...)` 等调用必须跟在 `method(handler)` 后面，不能丢；
        // 模板清单仍只登记主方法（校验已保证不会产生第二个方法）。
        routes.push(quote! {#path, #method(#handler) #modifiers});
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
    let metas_const = format_ident!("{}_ROUTE_METAS", const_prefix);
    let templates_entry = format_ident!("{}_ROUTE_TEMPLATE_ENTRY", const_prefix);
    let template_methods = templates.iter().map(|(method, _)| method);
    let template_paths = templates.iter().map(|(_, path)| path);
    let subject = args.subject.clone().unwrap_or_default();
    // 分组默认留空：模块路径只是路由定义所在位置，不是权限分组名。
    // adm 收到空 group 时按 `module` 查代码定义的分组目录，查不到整份拒绝。
    let group = match args.group.clone() {
        Some(group) => quote! { #group },
        None => quote! { "" },
    };
    let route_metas = templates.iter().map(|(method, path)| {
        let method = method.to_uppercase();
        let (op_code, op_name) = op_type_for(&method, path);
        let name = truncate_chars(&format!("{subject}-{op_name}"), 50);
        quote! {
            robotech::web::RouteTemplateMeta {
                method: #method,
                template: #path,
                name: #name,
                subject: #subject,
                op_type: #op_code,
                group: #group,
                module: module_path!(),
            }
        }
    });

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

        /// 本路由树注册的全部路由权限元数据（方法/模板/名称/主体/操作类型）。
        pub const #metas_const: &[robotech::web::RouteTemplateMeta] = &[
            #(#route_metas),*
        ];

        #[distributed_slice(robotech::web::ROUTE_TEMPLATE_SLICE)]
        static #templates_entry: fn() -> &'static [robotech::web::RouteTemplateMeta] =
            || #metas_const;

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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> syn::Result<RoutesArgs> {
        syn::parse_str(input)
    }

    #[test]
    fn parses_method_router_modifiers() {
        let args = parse(
            r#"("/oss/file/upload/{bucket}", post(upload).layer(DefaultBodyLimit::disable()))"#,
        )
        .expect("layer 链应当被解析");
        assert_eq!(args.method.to_string(), "post");
        assert_eq!(args.path.value(), "/oss/file/upload/{bucket}");
        assert!(!args.modifiers.is_empty(), "layer 链必须保留到生成代码");
        assert!(args.modifiers.to_string().contains("layer"));
    }

    #[test]
    fn rejects_method_changing_chain() {
        let err = parse(r#"("/x", get(x).put(y))"#).expect_err("改变 HTTP 方法的链必须报错");
        assert!(
            err.to_string().contains("请拆成两条路由"),
            "错误提示应告诉调用方如何修复: {err}"
        );
    }

    #[test]
    fn rejects_unexpected_trailing_tokens() {
        let err = parse(r#"("/x", get(x) + 1)"#).expect_err("非链式调用必须报错");
        assert!(err.to_string().contains("自定义路由只支持"));
    }

    #[test]
    fn keeps_modifiers_in_generated_route() {
        let args: RouterArgs =
            syn::parse_str(r#"routes[("/x", post(upload).layer(NoBodyLimit))]"#)
                .expect("routes 参数应当被解析");
        let input: ItemStruct = syn::parse_quote!(struct XxxRouter;);
        let expanded = router_macro(args, input).to_string();
        assert!(expanded.contains("route"));
        assert!(
            expanded.contains("layer"),
            "生成的 .route(...) 必须保留 .layer(...): {expanded}"
        );
    }
}
