#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::{
    collections::HashMap,
    error::Error,
    process::{Command, Stdio},
    thread,
    time::SystemTime,
};

use codex_usage_core::{
    BackendProvider, MonitorConfig, MonitorUpdate, UsageMonitor, UsageSnapshot,
    can_toggle_provider, default_log_path, install_provider_cli, log_info,
    save_persisted_providers, toggle_provider_selection,
};
use tao::{
    event::Event,
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
};
use tray_icon::{
    Icon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};

enum UserEvent {
    Monitor(MonitorUpdate),
    Menu(MenuEvent),
}

struct ProviderTray {
    provider: BackendProvider,
    tray: tray_icon::TrayIcon,
    monitor: UsageMonitor,
    status_item: MenuItem,
    install_item: MenuItem,
    refresh_item: MenuItem,
    provider_items: Vec<(BackendProvider, CheckMenuItem)>,
    logs_item: MenuItem,
    quit_item: MenuItem,
}

impl ProviderTray {
    fn new(
        provider: BackendProvider,
        active_providers: &[BackendProvider],
        base_config: &MonitorConfig,
        event_proxy: &EventLoopProxy<UserEvent>,
    ) -> Result<Self, Box<dyn Error>> {
        let initial_status = format!("Consultando uso de {}…", provider.display_name());
        let initial_tooltip = format!("Codex Tray — {}\n{initial_status}", provider.display_name());

        let menu = Menu::new();
        let status_item = MenuItem::new(&initial_status, false, None);
        let install_item = MenuItem::new("Instalar antigravity-usage (npm)", false, None);
        let refresh_item = MenuItem::new("Atualizar agora", true, None);
        let provider_submenu = Submenu::new("Provedores", true);
        let provider_items: Vec<(BackendProvider, CheckMenuItem)> = BackendProvider::ALL
            .iter()
            .map(|&candidate| {
                let item = CheckMenuItem::new(
                    candidate.display_name(),
                    can_toggle_provider(active_providers, candidate),
                    active_providers.contains(&candidate),
                    None,
                );
                (candidate, item)
            })
            .collect();
        for (_, item) in &provider_items {
            provider_submenu.append(item)?;
        }
        let logs_item = MenuItem::new("Abrir logs", true, None);
        let separator = PredefinedMenuItem::separator();
        let quit_item = MenuItem::new("Sair", true, None);

        menu.append(&status_item)?;
        if provider == BackendProvider::Antigravity {
            menu.append(&install_item)?;
        }
        menu.append(&refresh_item)?;
        menu.append(&provider_submenu)?;
        menu.append(&logs_item)?;
        menu.append(&separator)?;
        menu.append(&quit_item)?;

        let tray = TrayIconBuilder::new()
            .with_id(format!("codex-tray-windows-{}", provider.id()))
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(&initial_tooltip)
            .with_icon(usage_icon("—", "—", provider, false))
            .build()?;

        let monitor_proxy = event_proxy.clone();
        let monitor = UsageMonitor::start(base_config.for_provider(provider), move |update| {
            let _ = monitor_proxy.send_event(UserEvent::Monitor(update));
        })?;

        Ok(Self {
            provider,
            tray,
            monitor,
            status_item,
            install_item,
            refresh_item,
            provider_items,
            logs_item,
            quit_item,
        })
    }

    fn sync_provider_menu(&self, active_providers: &[BackendProvider]) {
        for &(candidate, ref item) in &self.provider_items {
            item.set_checked(active_providers.contains(&candidate));
            item.set_enabled(can_toggle_provider(active_providers, candidate));
        }
    }
}

enum MenuAction {
    Quit,
    Logs,
    Refresh(BackendProvider),
    Install(BackendProvider),
    ToggleProvider(BackendProvider),
}

fn resolve_menu_action(
    trays: &HashMap<BackendProvider, ProviderTray>,
    event: &MenuEvent,
) -> Option<MenuAction> {
    for entry in trays.values() {
        if event.id() == entry.quit_item.id() {
            return Some(MenuAction::Quit);
        }
        if event.id() == entry.logs_item.id() {
            return Some(MenuAction::Logs);
        }
        if event.id() == entry.refresh_item.id() {
            return Some(MenuAction::Refresh(entry.provider));
        }
        if event.id() == entry.install_item.id() {
            return Some(MenuAction::Install(entry.provider));
        }
        if let Some(&(target, _)) = entry
            .provider_items
            .iter()
            .find(|(_, item)| event.id() == item.id())
        {
            return Some(MenuAction::ToggleProvider(target));
        }
    }
    None
}

fn main() -> Result<(), Box<dyn Error>> {
    let base_config = MonitorConfig::default();
    let mut active_providers = base_config.active_providers();
    let active_names: Vec<&str> = active_providers
        .iter()
        .map(|provider| provider.display_name())
        .collect();
    eprintln!(
        "[Codex Tray] Iniciado. Consultando limites de {}…",
        active_names.join(", ")
    );

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let event_proxy = event_loop.create_proxy();
    let menu_proxy = event_proxy.clone();
    MenuEvent::set_event_handler(Some(move |event| {
        let _ = menu_proxy.send_event(UserEvent::Menu(event));
    }));

    let mut trays: HashMap<BackendProvider, ProviderTray> = HashMap::new();
    for &provider in &active_providers {
        let entry = ProviderTray::new(provider, &active_providers, &base_config, &event_proxy)?;
        trays.insert(provider, entry);
    }

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(UserEvent::Monitor(MonitorUpdate::Snapshot {
                provider,
                snapshot,
            })) => {
                if let Some(entry) = trays.get(&provider) {
                    eprintln!(
                        "[Codex Tray] Uso atualizado ({}): {}",
                        provider.display_name(),
                        snapshot.summary()
                    );
                    entry.install_item.set_enabled(false);
                    apply_snapshot(&entry.tray, &entry.status_item, provider, &snapshot);
                }
            }
            Event::UserEvent(UserEvent::Monitor(MonitorUpdate::Error { provider, message })) => {
                if let Some(entry) = trays.get(&provider) {
                    eprintln!(
                        "[Codex Tray] Erro ao consultar uso ({}): {message}",
                        provider.display_name()
                    );
                    if let Some(pkg) = provider.default_cli_package().filter(|pkg| {
                        message.contains(pkg) && message.contains("não foi encontrado")
                    }) {
                        entry.install_item.set_text(format!("Instalar {pkg} (npm)"));
                        entry.install_item.set_enabled(true);
                    } else {
                        entry.install_item.set_enabled(false);
                    }
                    entry.status_item.set_text(&message);
                    let tooltip = format!("Codex Tray — {}\n{message}", provider.display_name());
                    if let Err(error) = entry.tray.set_tooltip(Some(&tooltip)) {
                        eprintln!("[Codex Tray] Erro ao atualizar tooltip: {error}");
                    }
                    if let Err(error) = entry
                        .tray
                        .set_icon(Some(usage_icon("!", "!", provider, true)))
                    {
                        eprintln!("[Codex Tray] Erro ao atualizar ícone: {error}");
                    }
                }
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                let Some(action) = resolve_menu_action(&trays, &event) else {
                    return;
                };
                match action {
                    MenuAction::Quit => {
                        trays.clear();
                        *control_flow = ControlFlow::Exit;
                    }
                    MenuAction::Logs => open_log_file(),
                    MenuAction::Refresh(provider) => {
                        if let Some(entry) = trays.get(&provider) {
                            let status =
                                format!("Atualizando uso de {}…", provider.display_name());
                            entry.status_item.set_text(&status);
                            entry.monitor.refresh();
                        }
                    }
                    MenuAction::Install(provider) => {
                        if let Some(entry) = trays.get(&provider)
                            && let Some(package) = provider.default_cli_package()
                        {
                            entry.install_item.set_enabled(false);
                            entry
                                .status_item
                                .set_text(format!("Instalando {package} via npm…"));
                            let controller = entry.monitor.controller();
                            let install_proxy = event_proxy.clone();
                            let _ = thread::Builder::new()
                                .name("codex-tray-cli-install".to_owned())
                                .spawn(move || match install_provider_cli(provider) {
                                    Ok(()) => controller.refresh(),
                                    Err(_) => {
                                        let _ = install_proxy.send_event(UserEvent::Monitor(
                                            MonitorUpdate::Error {
                                                provider,
                                                message: format!(
                                                    "Falha ao instalar `{package}` via npm. Execute `npm install -g {package}` no terminal."
                                                ),
                                            },
                                        ));
                                    }
                                });
                        }
                    }
                    MenuAction::ToggleProvider(target) => {
                        if let Some(next_active) =
                            toggle_provider_selection(&active_providers, target)
                        {
                            let toggled_ok = if trays.remove(&target).is_some() {
                                log_info(&format!("disabling provider icon: {}", target.id()));
                                true
                            } else {
                                log_info(&format!("enabling provider icon: {}", target.id()));
                                match ProviderTray::new(
                                    target,
                                    &next_active,
                                    &base_config,
                                    &event_proxy,
                                ) {
                                    Ok(entry) => {
                                        trays.insert(target, entry);
                                        true
                                    }
                                    Err(error) => {
                                        eprintln!(
                                            "[Codex Tray] Erro ao criar ícone de {}: {error}",
                                            target.display_name()
                                        );
                                        false
                                    }
                                }
                            };

                            if toggled_ok {
                                active_providers = next_active;
                                if let Some(path) = &base_config.config_path {
                                    let _ = save_persisted_providers(path, &active_providers);
                                }
                            }
                        }

                        for entry in trays.values() {
                            entry.sync_provider_menu(&active_providers);
                        }
                    }
                }
            }
            _ => {}
        }
    });
}

fn open_log_file() {
    log_info("opening log file from tray menu");
    if let Some(path) = default_log_path() {
        let mut command = Command::new("cmd");
        command
            .args(["/C", "start", ""])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(all(target_os = "windows", not(debug_assertions)))]
        {
            use std::os::windows::process::CommandExt;

            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = command.spawn();
    }
}

fn apply_snapshot(
    tray: &tray_icon::TrayIcon,
    status_item: &MenuItem,
    provider: BackendProvider,
    snapshot: &UsageSnapshot,
) {
    let now = SystemTime::now();
    status_item.set_text(snapshot.menu_status_lines(now).join("  |  "));
    let tooltip = format!(
        "Codex Tray — {}\n{}",
        provider.display_name(),
        snapshot.tooltip(now)
    );
    if let Err(error) = tray.set_tooltip(Some(&tooltip)) {
        eprintln!("[Codex Tray] Erro ao atualizar tooltip: {error}");
    }
    let (five_hours, weekly) = snapshot.icon_usage_rows();
    if let Err(error) = tray.set_icon(Some(usage_icon(&five_hours, &weekly, provider, false))) {
        eprintln!("[Codex Tray] Erro ao atualizar ícone: {error}");
    }
}

fn provider_color(provider: BackendProvider) -> [u8; 4] {
    match provider {
        BackendProvider::Codex => [255, 255, 255, 255],
        BackendProvider::Claude => [255, 155, 66, 255],
        BackendProvider::CommandCode => [100, 210, 255, 255],
        BackendProvider::Antigravity => [255, 225, 70, 255],
    }
}

fn usage_icon(top: &str, bottom: &str, provider: BackendProvider, failed: bool) -> Icon {
    let mut rgba = vec![0; 32 * 32 * 4];
    let color = if failed {
        [255, 80, 80, 255]
    } else {
        provider_color(provider)
    };
    draw_icon_row(&mut rgba, top, 1, color);
    draw_icon_row(&mut rgba, bottom, 17, color);

    Icon::from_rgba(rgba, 32, 32).expect("generated tray icon is valid")
}

fn draw_icon_row(rgba: &mut [u8], text: &str, start_y: usize, color: [u8; 4]) {
    let glyphs: Vec<[u8; 5]> = text.chars().map(glyph).collect();
    let (scale_x, glyph_stride) = row_layout(glyphs.len());
    let layout = (scale_x, 3, glyph_stride);
    let width = glyphs.len().saturating_mul(glyph_stride);
    let start_x = (32usize.saturating_sub(width)) / 2;

    draw_glyphs(
        rgba,
        &glyphs,
        start_x.saturating_add(1),
        start_y.saturating_add(1),
        layout,
        [0, 0, 0, 220],
    );
    draw_glyphs(rgba, &glyphs, start_x, start_y, layout, color);
}

fn row_layout(glyph_count: usize) -> (usize, usize) {
    if glyph_count <= 2 { (5, 15) } else { (3, 9) }
}

fn draw_glyphs(
    rgba: &mut [u8],
    glyphs: &[[u8; 5]],
    start_x: usize,
    start_y: usize,
    layout: (usize, usize, usize),
    color: [u8; 4],
) {
    let (scale_x, scale_y, glyph_stride) = layout;
    for (index, rows) in glyphs.iter().enumerate() {
        for (y, row) in rows.iter().enumerate() {
            for x in 0..3 {
                if row & (1 << (2 - x)) == 0 {
                    continue;
                }
                for pixel_y in 0..scale_y {
                    for pixel_x in 0..scale_x {
                        let px = start_x + index * glyph_stride + x * scale_x + pixel_x;
                        let py = start_y + y * scale_y + pixel_y;
                        if px < 32 && py < 32 {
                            let offset = (py * 32 + px) * 4;
                            rgba[offset..offset + 4].copy_from_slice(&color);
                        }
                    }
                }
            }
        }
    }
}

fn glyph(character: char) -> [u8; 5] {
    match character {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        '/' => [0b001, 0b001, 0b010, 0b100, 0b100],
        '!' => [0b010, 0b010, 0b010, 0b000, 0b010],
        _ => [0b000, 0b000, 0b111, 0b000, 0b000],
    }
}

#[cfg(test)]
mod tests {
    use super::row_layout;

    #[test]
    fn makes_two_digit_rows_wider_than_three_digit_rows() {
        assert_eq!(row_layout(2), (5, 15));
        assert_eq!(row_layout(3), (3, 9));
    }
}
