//! # 关键字查询统一口径
//!
//! 全站所有「关键字 / 跨字段搜索」共用本模块，**禁止各服务再自己 split / 转义 / 拼 LIKE**。
//! 前端镜像实现见 `adm-web/src/lib/keyword.ts`（经 frontend-kit 分发全站），两侧语义必须一致。
//!
//! ## 口径
//!
//! 1. **多关键字 AND**：输入按空白（含全角空格 U+3000、Tab、换行）拆成多个关键字；
//!    一条记录必须**同时命中每一个关键字**才算命中。单个关键字在配置的多个
//!    `LIKE_COLUMNS` 之间是 OR（任一列包含即可）。
//! 2. **引号短语**：``"a b"``、中文引号 `“a b”` 包起来的内容视为一个关键字，内部空格不拆。
//!    未闭合的引号不报错，按「引号后的剩余内容为一个关键字」处理。
//! 3. **不区分大小写**：统一小写后做包含匹配。
//! 4. **通配符按字面量**：关键字里的 `%`、`_` 以及转义符 `!` 自身会被转义，
//!    不会当作 SQL 通配符；所有 LIKE 都必须带 `ESCAPE '!'`（sea-orm 用
//!    [`LikeExpr::escape`](sea_orm::sea_query::LikeExpr::escape) 显式声明）。
//! 5. 空白 / 只有分隔符的输入视为无关键字条件（不产生 `%%` 全表 LIKE）。
//!
//! ## 示例
//!
//! ```
//! use robotech::keyword::{like_patterns, matches_keywords, parse_keywords};
//!
//! assert_eq!(parse_keywords(" 张三  138 "), vec!["张三", "138"]);
//! assert_eq!(parse_keywords("\"a b\" c"), vec!["a b", "c"]);
//! assert_eq!(like_patterns("a_b"), vec!["%a!_b%"]);
//! assert!(matches_keywords("张三 13800000000", "张三 138"));
//! assert!(!matches_keywords("张三", "张三 138"));
//! ```

/// LIKE 统一转义符（所有 LIKE 语句显式 `ESCAPE '!'`）。
pub const LIKE_ESCAPE_CHAR: char = '!';

/// # 解析关键字查询串
///
/// 按空白拆分，支持 ASCII 双引号 `"..."` 与中文引号 `“...”` 包裹的短语；
/// 去掉首尾空白、过滤空串，并按小写去重（保留首次出现的原始大小写与顺序）。
///
/// ## 参数
/// * `input` - 用户输入的原始关键字串
///
/// ## 返回值
/// 返回规范化后的关键字列表；空串或纯空白返回空列表
pub fn parse_keywords(input: &str) -> Vec<String> {
    let mut keywords: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    let flush = |current: &mut String, keywords: &mut Vec<String>| {
        let token = current.trim();
        if !token.is_empty() {
            let key = token.to_lowercase();
            if !keywords
                .iter()
                .any(|existing| existing.to_lowercase() == key)
            {
                keywords.push(token.to_string());
            }
        }
        current.clear();
    };

    for ch in input.chars() {
        match quote {
            Some(closing) => {
                if ch == closing {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' => quote = Some('"'),
                '“' => quote = Some('”'),
                c if c.is_whitespace() => flush(&mut current, &mut keywords),
                c => current.push(c),
            },
        }
    }
    // 未闭合的引号：把已读到的内容当作最后一个关键字，不报错
    flush(&mut current, &mut keywords);
    keywords
}

/// # 转义 LIKE 字面量
///
/// 把 `!`、`%`、`_` 前加 `!`，使关键字中的通配符按普通字符匹配。
///
/// ## 参数
/// * `token` - 单个关键字（已小写或未小写均可）
///
/// ## 返回值
/// 可直接拼进 `%...%` 的转义后片段
pub fn escape_like(token: &str) -> String {
    let mut escaped = String::with_capacity(token.len() + 4);
    for ch in token.chars() {
        if matches!(ch, LIKE_ESCAPE_CHAR | '%' | '_') {
            escaped.push(LIKE_ESCAPE_CHAR);
        }
        escaped.push(ch);
    }
    escaped
}

/// # 单个关键字的 LIKE 包含模式
///
/// 统一转小写后转义通配符，返回 `%token%`；配合 `ESCAPE '!'` 使用。
///
/// ## 参数
/// * `token` - 单个关键字
///
/// ## 返回值
/// 返回 `%...%` 形式的 LIKE 模式（小写）
pub fn like_pattern(token: &str) -> String {
    format!("%{}%", escape_like(&token.to_lowercase()))
}

/// # 关键字查询串的 LIKE 包含模式列表
///
/// 按 [`parse_keywords`] 拆分后逐个生成 [`like_pattern`]；用于手写 SQL / 自定义条件。
///
/// ## 参数
/// * `input` - 用户输入的原始关键字串
///
/// ## 返回值
/// 返回与关键字一一对应的 LIKE 模式列表；无关键字时为空列表
pub fn like_patterns(input: &str) -> Vec<String> {
    parse_keywords(input)
        .iter()
        .map(|token| like_pattern(token))
        .collect()
}

/// # 内存匹配：多关键字 AND
///
/// 把 `haystack` 与所有关键字统一转小写后做包含判断：
/// 每个关键字都能在 `haystack` 中找到才算命中（等价于单个关键字在多列 OR 后取 AND）。
///
/// ## 参数
/// * `haystack` - 待匹配文本（可把多列拼成一个字符串传入）
/// * `query` - 用户输入的原始关键字串
///
/// ## 返回值
/// 全部关键字都命中返回 `true`；无关键字恒为 `true`
pub fn matches_keywords(haystack: &str, query: &str) -> bool {
    let keywords = parse_keywords(query);
    matches_keyword_tokens(&haystack.to_lowercase(), &keywords)
}

/// # 内存匹配（已预处理）
///
/// 调用方已有小写文本与关键字列表时使用，避免在循环里重复解析与小写转换。
///
/// ## 参数
/// * `haystack_lower` - 已转小写的待匹配文本
/// * `keywords` - [`parse_keywords`] 产出的关键字列表
///
/// ## 返回值
/// 全部关键字都包含在文本中返回 `true`
pub fn matches_keyword_tokens(haystack_lower: &str, keywords: &[String]) -> bool {
    keywords
        .iter()
        .all(|token| haystack_lower.contains(&token.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_ascii_and_fullwidth_whitespace() {
        assert_eq!(parse_keywords(" 张三  138 "), vec!["张三", "138"]);
        assert_eq!(
            parse_keywords("张三\u{3000}138\tadmin\nuser"),
            vec!["张三", "138", "admin", "user"]
        );
    }

    #[test]
    fn keeps_quoted_phrases_together() {
        assert_eq!(parse_keywords("\"a b\" c"), vec!["a b", "c"]);
        assert_eq!(parse_keywords("“张 三” 138"), vec!["张 三", "138"]);
        // 未闭合引号：剩余内容作为一个关键字，不报错
        assert_eq!(parse_keywords("\"a b c"), vec!["a b c"]);
        assert_eq!(parse_keywords("x \"y z"), vec!["x", "y z"]);
    }

    #[test]
    fn dedupes_case_insensitively_and_keeps_first_case() {
        assert_eq!(
            parse_keywords("Admin admin ADMIN 138"),
            vec!["Admin", "138"]
        );
    }

    #[test]
    fn empty_or_blank_input_has_no_keywords() {
        assert!(parse_keywords("").is_empty());
        assert!(parse_keywords(" \t\n\u{3000} ").is_empty());
        assert!(parse_keywords("\"\"").is_empty());
        assert!(like_patterns("   ").is_empty());
    }

    #[test]
    fn escapes_like_wildcards_and_escape_char() {
        assert_eq!(escape_like("100%"), "100!%");
        assert_eq!(escape_like("a_b"), "a!_b");
        assert_eq!(escape_like("!x"), "!!x");
        assert_eq!(escape_like("a!%_b"), "a!!!%!_b");
        assert_eq!(like_pattern("Ab_C"), "%ab!_c%");
    }

    #[test]
    fn like_patterns_lowercases_and_splits() {
        assert_eq!(like_patterns("Hello WORLD"), vec!["%hello%", "%world%"]);
        assert_eq!(like_patterns("a_b 100%"), vec!["%a!_b%", "%100!%%"]);
    }

    #[test]
    fn matches_keywords_requires_all_keywords() {
        let haystack = "张三 13800000000 南宁";
        assert!(matches_keywords(haystack, "张三 138"));
        assert!(matches_keywords(haystack, "张三\t138"));
        assert!(!matches_keywords(haystack, "张三 139"));
        assert!(!matches_keywords("张三", "张三 138"));
        assert!(matches_keywords("张三", "  "));
        assert!(matches_keywords("某条数据", ""));
    }

    #[test]
    fn matches_keywords_is_case_insensitive() {
        assert!(matches_keywords("Admin User", "admin USER"));
        // 内存匹配是字面量包含：`%` / `_` 不是通配符
        assert!(matches_keywords("a_b", "A_B"));
        assert!(!matches_keywords("axb", "a_b"));
        assert!(matches_keywords("进度 100% 完成", "100%"));
        assert!(!matches_keywords("进度 1000 完成", "100%"));
    }

    #[test]
    fn matches_keyword_tokens_uses_preprocessed_haystack() {
        let keywords = parse_keywords("张三 138");
        assert!(matches_keyword_tokens("张三 138", &keywords));
        assert!(!matches_keyword_tokens("张三", &keywords));
    }
}
