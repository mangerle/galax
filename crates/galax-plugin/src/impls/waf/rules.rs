//! WAF 规则编译、转换视图扫描、例外白名单与匹配结果模型。

use std::borrow::Cow;
use std::collections::HashSet;

use galax_plugin_schema::waf::{
    WAF_BUILTIN_RULES, WafBuiltinMatcher, WafBuiltinRule, WafConfig, WafSeverity, WafTarget,
};
use regex::bytes::{RegexBuilder, RegexSet, RegexSetBuilder};

use super::sql_lexer::detect_sqli;
use super::transform::{DecodeMode, TransformViews};
use super::xss_lexer::detect_xss;

/// 单条检测命中的结构化结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WafMatch {
    pub(crate) rule_id: Cow<'static, str>,
    pub(crate) score: u32,
    pub(crate) severity: WafSeverity,
    pub(crate) target: WafTarget,
    pub(crate) field_name: Option<String>,
    pub(crate) message: Cow<'static, str>,
    pub(crate) tags: Vec<String>,
}

/// 单个待扫描输入的来源、字段名、原始字节与解码语义。
pub(crate) struct ScanInput<'a> {
    pub(crate) target: WafTarget,
    pub(crate) field_name: Option<&'a str>,
    pub(crate) bytes: &'a [u8],
    pub(crate) decode: DecodeMode,
}

struct CompiledCustomRule {
    id: String,
    score: u32,
    severity: WafSeverity,
    targets: Vec<WafTarget>,
    message: Option<String>,
    tags: Vec<String>,
}

struct CompiledCustomSet {
    rules: Vec<CompiledCustomRule>,
    pattern_set: RegexSet,
}

struct CompiledExclusion {
    rule_ids: HashSet<String>,
    target: WafTarget,
    name: Option<String>,
}

/// 预编译 WAF 规则集合（按配置代际不可变共享）。
pub(crate) struct CompiledWaf {
    builtins: Vec<&'static WafBuiltinRule>,
    regex_builtins: Vec<usize>,
    regex_set: Option<RegexSet>,
    lexer_builtins: Vec<usize>,
    structural_builtins: Vec<usize>,
    has_sql_lexer: bool,
    custom: Option<CompiledCustomSet>,
    exclusions: Vec<CompiledExclusion>,
    threshold: u32,
}

impl CompiledWaf {
    /// 编译配置中启用的内置规则、自定义规则与例外白名单。
    ///
    /// # Errors
    /// 正则编译失败、内置规则集合构建失败或自定义规则集合构建失败时返回中文错误。
    pub(crate) fn compile(config: &WafConfig) -> anyhow::Result<Self> {
        let enabled_groups: HashSet<_> = config.rules.iter().copied().collect();
        let mut builtins = Vec::with_capacity(WAF_BUILTIN_RULES.len());
        let mut regex_builtins = Vec::with_capacity(WAF_BUILTIN_RULES.len());
        let mut patterns = Vec::with_capacity(WAF_BUILTIN_RULES.len());
        let mut lexer_builtins = Vec::with_capacity(2);
        let mut structural_builtins = Vec::with_capacity(4);
        let mut has_sql_lexer = false;

        for def in WAF_BUILTIN_RULES {
            if !enabled_groups.contains(&def.group) {
                continue;
            }
            let index = builtins.len();
            builtins.push(def);
            match def.matcher {
                WafBuiltinMatcher::Regex(pattern) => {
                    RegexBuilder::new(pattern)
                        .unicode(false)
                        .build()
                        .map_err(|error| {
                            anyhow::anyhow!("编译 WAF 内置规则 [{}] 正则失败: {:?}", def.id, error)
                        })?;
                    regex_builtins.push(index);
                    patterns.push(pattern);
                }
                WafBuiltinMatcher::SqlLexer => {
                    has_sql_lexer = true;
                    lexer_builtins.push(index);
                }
                WafBuiltinMatcher::XssLexer => lexer_builtins.push(index),
                WafBuiltinMatcher::Structural(_) => structural_builtins.push(index),
            }
        }

        let regex_set = if patterns.is_empty() {
            None
        } else {
            let mut set_builder = RegexSetBuilder::new(&patterns);
            set_builder.unicode(false);
            Some(
                set_builder
                    .build()
                    .map_err(|error| anyhow::anyhow!("编译 WAF 内置规则集合失败: {:?}", error))?,
            )
        };

        let custom = if config.custom_rules.is_empty() {
            None
        } else {
            let mut rules = Vec::with_capacity(config.custom_rules.len());
            let mut patterns = Vec::with_capacity(config.custom_rules.len());
            for rule in &config.custom_rules {
                RegexBuilder::new(&rule.pattern)
                    .unicode(false)
                    .build()
                    .map_err(|error| {
                        anyhow::anyhow!("编译 WAF 自定义规则 [{}] 正则失败: {:?}", rule.id, error)
                    })?;
                rules.push(CompiledCustomRule {
                    id: rule.id.clone(),
                    score: rule.score,
                    severity: rule.severity,
                    targets: rule.targets.clone(),
                    message: rule.message.clone(),
                    tags: rule.tags.clone(),
                });
                patterns.push(rule.pattern.clone());
            }
            let mut set_builder = RegexSetBuilder::new(&patterns);
            set_builder.unicode(false);
            let pattern_set = set_builder
                .build()
                .map_err(|error| anyhow::anyhow!("编译 WAF 自定义规则集合失败: {:?}", error))?;
            Some(CompiledCustomSet { rules, pattern_set })
        };

        let exclusions = config
            .exclusions
            .iter()
            .map(|exclusion| CompiledExclusion {
                rule_ids: exclusion.rule_ids.iter().cloned().collect(),
                target: exclusion.target,
                name: exclusion.name.clone(),
            })
            .collect();

        Ok(Self {
            builtins,
            regex_builtins,
            regex_set,
            lexer_builtins,
            structural_builtins,
            has_sql_lexer,
            custom,
            exclusions,
            threshold: config.anomaly_threshold,
        })
    }

    pub(crate) fn threshold(&self) -> u32 {
        self.threshold
    }

    /// 返回已启用的请求级结构规则定义，供请求头阶段扫描。
    pub(crate) fn structural_defs(&self) -> impl Iterator<Item = &'static WafBuiltinRule> + '_ {
        self.structural_builtins
            .iter()
            .map(|&index| self.builtins[index])
    }

    /// 判断内置规则在指定来源/字段上是否被例外白名单豁免。
    pub(crate) fn is_excluded_rule(
        &self,
        def: &WafBuiltinRule,
        target: WafTarget,
        field_name: Option<&str>,
    ) -> bool {
        self.is_excluded(def.id, Some(def.group.rule_id()), target, field_name)
    }

    /// 扫描单个输入的所有变换视图并返回命中列表。
    pub(crate) fn scan_input(&self, input: &ScanInput<'_>) -> Vec<WafMatch> {
        if input.bytes.is_empty() || (self.builtins.is_empty() && self.custom.is_none()) {
            return Vec::new();
        }
        let include_sql_norm = self.has_sql_lexer || self.custom.is_some();
        let views = TransformViews::build(input.bytes, input.decode, include_sql_norm);
        let mut matches = Vec::new();
        let mut builtin_matched = vec![false; self.builtins.len()];
        let mut custom_matched = self
            .custom
            .as_ref()
            .map_or_else(Vec::new, |custom| vec![false; custom.rules.len()]);

        for view in views.iter() {
            self.scan_view_into(
                view,
                input,
                &mut builtin_matched,
                &mut custom_matched,
                &mut matches,
            );
        }
        matches
    }

    fn scan_view_into(
        &self,
        view: &[u8],
        input: &ScanInput<'_>,
        builtin_matched: &mut [bool],
        custom_matched: &mut [bool],
        matches: &mut Vec<WafMatch>,
    ) {
        if let Some(regex_set) = &self.regex_set {
            for pattern_index in regex_set.matches(view).iter() {
                let builtin_index = self.regex_builtins[pattern_index];
                if builtin_matched[builtin_index] {
                    continue;
                }
                let def = self.builtins[builtin_index];
                if !builtin_applies(def, input.target, input.field_name) {
                    continue;
                }
                builtin_matched[builtin_index] = true;
                if !self.is_excluded_rule(def, input.target, input.field_name) {
                    matches.push(make_builtin_match(def, input.target, input.field_name));
                }
            }
        }

        for &builtin_index in &self.lexer_builtins {
            if builtin_matched[builtin_index] {
                continue;
            }
            let def = self.builtins[builtin_index];
            if !builtin_applies(def, input.target, input.field_name) {
                continue;
            }
            let hit = match def.matcher {
                WafBuiltinMatcher::SqlLexer => detect_sqli(view),
                WafBuiltinMatcher::XssLexer => detect_xss(view),
                _ => false,
            };
            if !hit {
                continue;
            }
            builtin_matched[builtin_index] = true;
            if !self.is_excluded_rule(def, input.target, input.field_name) {
                matches.push(make_builtin_match(def, input.target, input.field_name));
            }
        }

        let Some(custom) = &self.custom else {
            return;
        };
        for index in custom.pattern_set.matches(view).iter() {
            if custom_matched[index] {
                continue;
            }
            custom_matched[index] = true;
            let rule = &custom.rules[index];
            if !rule.targets.contains(&input.target)
                || self.is_excluded(&rule.id, None, input.target, input.field_name)
            {
                continue;
            }
            matches.push(WafMatch {
                rule_id: Cow::Owned(rule.id.clone()),
                score: rule.score,
                severity: rule.severity,
                target: input.target,
                field_name: input.field_name.map(str::to_string),
                message: rule
                    .message
                    .clone()
                    .map_or(Cow::Borrowed("自定义规则命中"), Cow::Owned),
                tags: rule.tags.clone(),
            });
        }
    }

    fn is_excluded(
        &self,
        rule_id: &str,
        group_id: Option<&str>,
        target: WafTarget,
        field_name: Option<&str>,
    ) -> bool {
        self.exclusions.iter().any(|exclusion| {
            (exclusion.rule_ids.contains(rule_id)
                || group_id.is_some_and(|group| exclusion.rule_ids.contains(group)))
                && exclusion.target == target
                && match &exclusion.name {
                    None => true,
                    Some(expected) => field_name.is_some_and(|actual| {
                        if target == WafTarget::Header {
                            expected.eq_ignore_ascii_case(actual)
                        } else {
                            expected == actual
                        }
                    }),
                }
        })
    }
}

/// 构造内置规则命中结果，统一日志、评分与标签来源。
pub(crate) fn make_builtin_match(
    def: &'static WafBuiltinRule,
    target: WafTarget,
    field_name: Option<&str>,
) -> WafMatch {
    WafMatch {
        rule_id: Cow::Borrowed(def.id),
        score: def.score,
        severity: def.severity,
        target,
        field_name: field_name.map(str::to_string),
        message: Cow::Borrowed(def.message),
        tags: def.tags.iter().map(|tag| (*tag).to_string()).collect(),
    }
}

fn builtin_applies(def: &WafBuiltinRule, target: WafTarget, field_name: Option<&str>) -> bool {
    if !def.targets.contains(&target) {
        return false;
    }
    match def.field_name {
        None => true,
        Some(expected) => field_name.is_some_and(|actual| {
            if target == WafTarget::Header {
                expected.eq_ignore_ascii_case(actual)
            } else {
                expected == actual
            }
        }),
    }
}
