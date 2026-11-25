// OpenRevo - Universal Shortcut Bus (Route 2 Implementation)
// Provides zero-overhead, declarative global shortcuts for plugins and system automation.

pub mod types;
pub mod dispatcher;
pub mod manager;

pub use types::{ParsedKeyCombo, ShortcutAction, ShortcutBinding};
pub use manager::{
    check_match_and_trigger, get_all_shortcuts, load_plugin_shortcuts, register_shortcut,
    unload_plugin_shortcuts, unregister_shortcut,
};

/// Initialize default system shortcuts and load plugin shortcuts
pub fn init_shortcuts() {
    crate::log_info!("SHORTCUTS", "Initializing OpenRevo Universal Shortcut Bus...");

    // ------------------------------------------------------------------
    // 默认全局快捷键一律「注册但默认禁用」(enabled: false)
    //
    // 原因（2026-11-25 用户实测反馈）：这三个组合全是全局低级键盘钩子，且 swallow=false
    // 不拦截按键。Ctrl+Shift+F / Ctrl+Shift+R 恰好是 IDEA、VSCode 的「全项目搜索」与
    // 「全局替换」，Java 后端每天按几十次 —— 用户每按一次搜索，风扇就切一次强冷，
    // 表现为「一键强冷莫名其妙自己触发」。Ctrl+Shift+M 同理会误触性能模式。
    //
    // 这些动作都有硬件副作用（风扇满转、噪音、功耗跳变），不适合默认挂在常用组合上。
    // 保留注册是为了让插件/UI 仍能通过 register_custom_shortcut 或设置页把 enabled
    // 打开（届时可按需改 combo），但默认绝不主动抢键。
    // ------------------------------------------------------------------
    register_shortcut(ShortcutBinding {
        id: "sys_fan_boost".to_string(),
        name: "一键全速强冷切换".to_string(),
        combo: "Ctrl+Shift+F".to_string(),
        action: ShortcutAction::ToggleFanBoost,
        osd: true,
        enabled: false,
        swallow: false,
        plugin_id: None,
    });

    register_shortcut(ShortcutBinding {
        id: "sys_cycle_power_mode".to_string(),
        name: "循环切换性能模式".to_string(),
        combo: "Ctrl+Shift+M".to_string(),
        action: ShortcutAction::CyclePowerMode,
        osd: true,
        enabled: false,
        swallow: false,
        plugin_id: None,
    });

    register_shortcut(ShortcutBinding {
        id: "sys_toggle_refresh_rate".to_string(),
        name: "屏幕刷新率瞬切 (高刷/省电)".to_string(),
        combo: "Ctrl+Shift+R".to_string(),
        action: ShortcutAction::ToggleRefreshRate,
        osd: true,
        enabled: false,
        swallow: false,
        plugin_id: None,
    });
}
