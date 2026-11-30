use crate::{browser, platform, ui, update};
use cef::*;
use std::{
    cell::RefCell,
    sync::{Arc, Mutex},
};

#[allow(clippy::arc_with_non_send_sync)]
pub fn run(main_args: &MainArgs, command_line: &CommandLine, sandbox_info: *mut u8) -> i32 {
    let process_type = CefString::from("type");
    let is_browser_process = command_line.has_switch(Some(&process_type)) != 1;
    let exit_code = execute_process(Some(main_args), None, sandbox_info);

    if !is_browser_process {
        return exit_code;
    }
    if exit_code != -1 {
        platform::show_fatal_error(&format!(
            "CEF завершил browser process с кодом {exit_code} до инициализации."
        ));
        return exit_code;
    }

    let root_cache_path = std::env::var_os("LOCALAPPDATA")
        .map(|path| {
            std::path::PathBuf::from(path)
                .join("Kockers Browser")
                .join("CEF")
        })
        .and_then(|path| path.into_os_string().into_string().ok());
    let Some(root_cache_path) = root_cache_path else {
        platform::show_fatal_error("Не удалось определить каталог данных LOCALAPPDATA.");
        return 1;
    };

    let preferences = crate::storage::load_preferences();
    for (enabled, name) in [
        (preferences.hardware_acceleration, "disable-gpu"),
        (preferences.smooth_scrolling, "disable-smooth-scrolling"),
        (
            preferences.background_throttling,
            "disable-background-timer-throttling",
        ),
        (
            preferences.background_throttling,
            "disable-backgrounding-occluded-windows",
        ),
        (
            preferences.background_throttling,
            "disable-renderer-backgrounding",
        ),
    ] {
        if !enabled {
            command_line.append_switch(Some(&CefString::from(name)));
        }
    }

    let controller = Arc::new(Mutex::new(browser::BrowserController::default()));
    let mut app = KockersApp::new(controller);
    let settings = Settings {
        root_cache_path: CefString::from(root_cache_path.as_str()),
        no_sandbox: 0,
        multi_threaded_message_loop: 0,
        external_message_pump: 0,
        windowless_rendering_enabled: 0,
        ..Default::default()
    };

    if initialize(
        Some(main_args),
        Some(&settings),
        Some(&mut app),
        sandbox_info,
    ) != 1
    {
        return 1;
    }

    let updated = CefString::from("updated");
    if command_line.has_switch(Some(&updated)) == 1 {
        ui::pages::mark_updated();
    }
    let disable_update = CefString::from("disable-update-check");
    if command_line.has_switch(Some(&disable_update)) == 0 {
        update::start();
    }
    run_message_loop();
    platform::clear_image_cache();
    shutdown();
    crate::extensions::apply_pending_removals();
    crate::extensions::restart_if_requested();
    0
}

wrap_app! {
    struct KockersApp {
        controller: Arc<Mutex<browser::BrowserController>>,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            if process_type.is_none()
                && let Some(command_line) = command_line
            {
                crate::extensions::configure_command_line(command_line);
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(KockersBrowserProcessHandler::new(
                RefCell::new(None),
                self.controller.clone(),
            ))
        }
    }
}

wrap_browser_process_handler! {
    struct KockersBrowserProcessHandler {
        client: RefCell<Option<Client>>,
        controller: Arc<Mutex<browser::BrowserController>>,
    }

    impl BrowserProcessHandler {
        fn default_client(&self) -> Option<Client> {
            self.client.borrow().as_ref().cloned()
        }

        fn on_already_running_app_relaunch(
            &self,
            _command_line: Option<&mut CommandLine>,
            _current_directory: Option<&CefString>,
        ) -> i32 {
            let window = browser::lock_controller(&self.controller).window();
            if unsafe { platform::window_is_valid(window) } {
                unsafe { platform::focus_address(window) };
                return 1;
            }
            let client = self.client.borrow().as_ref().cloned();
            let Some(client) = client else {
                return 0;
            };
            *browser::lock_controller(&self.controller) = browser::BrowserController::default();
            match platform::create_main_window(self.controller.clone()) {
                Ok(window) => browser::create_main_browser(window, self.controller.clone(), client),
                Err(error) => platform::show_fatal_error(&error),
            }
            1
        }

        fn on_context_initialized(&self) {
            debug_assert_ne!(currently_on(ThreadId::UI), 0);

            if let Some(context) = request_context_get_global_context() {
                for name in ["download_bubble_enabled", "download_bubble.partial_view_enabled"] {
                    let Some(mut value) = value_create() else { continue };
                    value.set_bool(0);
                    let mut error = CefString::default();
                    context.set_preference(
                        Some(&CefString::from(name)),
                        Some(&mut value),
                        Some(&mut error),
                    );
                }
            }

            let client = browser::KockersClient::new(self.controller.clone());
            *self.client.borrow_mut() = Some(client);
            let client = self.client.borrow();
            let Some(client) = client.as_ref().cloned() else {
                platform::show_fatal_error("Не удалось сохранить обработчик CEF.");
                quit_message_loop();
                return;
            };

            match platform::create_main_window(self.controller.clone()) {
                Ok(window) => browser::create_main_browser(window, self.controller.clone(), client),
                Err(error) => {
                    platform::show_fatal_error(&error);
                    quit_message_loop();
                }
            }
        }
    }
}
