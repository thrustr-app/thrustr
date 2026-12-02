use std::collections::BTreeMap;

pub mod cache;
pub mod config;
pub mod dirs;
pub mod download;
pub mod http;
pub mod kv_store;
mod scheduler;

#[doc(hidden)]
pub mod wit {
    pub mod plugin {
        wit_bindgen::generate!({
            world: "plugin",
            pub_export_macro: true,
            export_macro_name: "export_plugin",
        });
    }

    pub mod auth {
        wit_bindgen::generate!({
            world: "auth-capability",
            pub_export_macro: true,
            export_macro_name: "export_auth",
            with: {
                "thrustr:plugin/types@0.1.0": crate::wit::plugin::thrustr::plugin::types,
            },
        });
    }

    pub mod config {
        wit_bindgen::generate!({
            world: "config-capability",
            pub_export_macro: true,
            export_macro_name: "export_config",
            with: {
                "thrustr:plugin/types@0.1.0": crate::wit::plugin::thrustr::plugin::types,
            },
        });
    }

    pub mod scheduler {
        wit_bindgen::generate!({
            world: "scheduler-capability",
            pub_export_macro: true,
            export_macro_name: "export_scheduler",
            with: {
                "thrustr:plugin/types@0.1.0": crate::wit::plugin::thrustr::plugin::types,
            },
        });
    }

    pub mod storefront {
        wit_bindgen::generate!({
            world: "storefront-capability",
            pub_export_macro: true,
            export_macro_name: "export_storefront",
            with: {
                "thrustr:plugin/types@0.1.0": crate::wit::plugin::thrustr::plugin::types,
                "thrustr:plugin/download@0.1.0": crate::wit::plugin::thrustr::plugin::download,
            },
        });
    }
}

pub use pdk_macros::export;
pub use wit::auth::exports::thrustr::plugin::auth::{
    LoginCallback, LoginFlow, LoginForm, LoginRequest,
};
pub use wit::config::exports::thrustr::plugin::config::ComboboxOption;
pub use wit::plugin::thrustr::plugin::download::{DownloadPhase, PhaseProgress, Reporter};
pub use wit::plugin::thrustr::plugin::types::{
    Error, FieldValue, Game, GameVersion, GameVersionDetails, Platform,
};

impl Error {
    /// Credentials are missing, expired or rejected. Deactivates the plugin
    /// until the user logs in again.
    pub fn auth(message: impl Into<String>) -> Self {
        Error::Auth(message.into())
    }

    /// The user's configuration is invalid, e.g. a path that doesn't exist.
    /// Deactivates the plugin until the user saves its configuration again.
    pub fn config(message: impl Into<String>) -> Self {
        Error::Config(message.into())
    }

    /// Anything else, such as network failures or bugs. The plugin stays
    /// active.
    pub fn other(message: impl Into<String>) -> Self {
        Error::Other(message.into())
    }
}

impl FieldValue {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            FieldValue::Text(text) => Some(text),
            FieldValue::List(_) => None,
        }
    }

    pub fn as_list(&self) -> Option<&[String]> {
        match self {
            FieldValue::Text(_) => None,
            FieldValue::List(values) => Some(values),
        }
    }
}

#[doc(hidden)]
pub mod __private {
    pub use crate::scheduler::{Task, cancel, decode, millis, schedule, task_arg};

    pub fn no_options(field_id: &str) -> crate::Error {
        crate::Error::other(format!("the plugin provides no options for `{field_id}`"))
    }

    pub struct Plugin;
    pub struct Auth;
    pub struct Config;
    pub struct Scheduler;
    pub struct Storefront;

    #[diagnostic::on_unimplemented(
        message = "`{Self}` implements a pdk trait that is not exported",
        label = "missing `#[pdk::export]`",
        note = "add `#[pdk::export]` above this `impl` block"
    )]
    pub trait Exported<Capability> {}
}

pub trait Plugin: __private::Exported<__private::Plugin> {
    fn init() -> impl Future<Output = Result<(), Error>>;
}

pub trait Auth: Plugin + __private::Exported<__private::Auth> {
    fn login_flow() -> impl Future<Output = Result<Option<LoginFlow>, Error>> {
        async { Ok(None) }
    }

    fn login(request: LoginRequest) -> impl Future<Output = Result<(), Error>>;

    fn logout() -> impl Future<Output = Result<(), Error>> {
        async { Ok(()) }
    }
}

#[allow(unused_variables)]
pub trait Config: Plugin + __private::Exported<__private::Config> {
    fn validate(fields: BTreeMap<String, FieldValue>) -> impl Future<Output = Result<(), Error>> {
        async { Ok(()) }
    }

    #[doc(hidden)]
    fn options(field_id: String) -> impl Future<Output = Result<Vec<ComboboxOption>, Error>>;
}

#[allow(unused_variables)]
pub trait Storefront: Plugin + __private::Exported<__private::Storefront> {
    fn games() -> impl Future<Output = Result<Vec<Game>, Error>>;

    fn game_versions(
        game: Game,
        version_path: Vec<String>,
    ) -> impl Future<Output = Result<Vec<GameVersion>, Error>>;

    fn game_version_details(
        game: Game,
        version_path: Vec<String>,
    ) -> impl Future<Output = Result<GameVersionDetails, Error>>;

    fn download(
        game: Game,
        version_path: Vec<String>,
        reporter: &Reporter,
    ) -> impl Future<Output = Result<(), Error>> {
        async { Err(Error::other("downloads are not supported yet")) }
    }
}

pub trait Scheduler: Plugin + __private::Exported<__private::Scheduler> {
    #[doc(hidden)]
    type Task: __private::Task;

    #[doc(hidden)]
    fn periodic() -> Vec<(Self::Task, std::time::Duration)>;

    #[doc(hidden)]
    fn run(task: Self::Task, args: Vec<u8>) -> impl Future<Output = Result<(), Error>>;
}

#[doc(hidden)]
#[macro_export]
macro_rules! __export {
    (Plugin, $ty:ty) => {
        const _: () = {
            impl $crate::__private::Exported<$crate::__private::Plugin> for $ty {}

            struct Guest;

            impl $crate::wit::plugin::exports::thrustr::plugin::base::Guest for Guest {
                async fn init() -> std::result::Result<(), $crate::Error> {
                    <$ty as $crate::Plugin>::init().await
                }
            }

            $crate::wit::plugin::export_plugin! { Guest with_types_in $crate::wit::plugin }
        };
    };
    (Auth, $ty:ty) => {
        const _: () = {
            impl $crate::__private::Exported<$crate::__private::Auth> for $ty {}

            struct Guest;

            impl $crate::wit::auth::exports::thrustr::plugin::auth::Guest for Guest {
                async fn get_login_flow() -> std::result::Result<Option<$crate::LoginFlow>, $crate::Error> {
                    <$ty as $crate::Auth>::login_flow().await
                }
                async fn login(request: $crate::LoginRequest) -> std::result::Result<(), $crate::Error> {
                    <$ty as $crate::Auth>::login(request).await
                }
                async fn logout() -> std::result::Result<(), $crate::Error> {
                    <$ty as $crate::Auth>::logout().await
                }
            }

            $crate::wit::auth::export_auth! { Guest with_types_in $crate::wit::auth }
        };
    };
    (Config, $ty:ty) => {
        const _: () = {
            impl $crate::__private::Exported<$crate::__private::Config> for $ty {}

            struct Guest;

            impl $crate::wit::config::exports::thrustr::plugin::config::Guest for Guest {
                async fn validate(
                    fields: ::std::collections::BTreeMap<String, $crate::FieldValue>,
                ) -> std::result::Result<(), $crate::Error> {
                    <$ty as $crate::Config>::validate(fields).await
                }
                async fn options(
                    field_id: String,
                ) -> std::result::Result<Vec<$crate::ComboboxOption>, $crate::Error> {
                    <$ty as $crate::Config>::options(field_id).await
                }
            }

            $crate::wit::config::export_config! { Guest with_types_in $crate::wit::config }
        };
    };
    (Scheduler, $ty:ty) => {
        const _: () = {
            impl $crate::__private::Exported<$crate::__private::Scheduler> for $ty {}

            struct Guest;

            impl $crate::wit::scheduler::exports::thrustr::plugin::scheduler::Guest for Guest {
                async fn periodic() -> Vec<$crate::wit::scheduler::exports::thrustr::plugin::scheduler::PeriodicTask> {
                    <$ty as $crate::Scheduler>::periodic()
                        .into_iter()
                        .map(|(task, interval)| $crate::wit::scheduler::exports::thrustr::plugin::scheduler::PeriodicTask {
                            task: $crate::__private::Task::name(&task).to_owned(),
                            interval_ms: $crate::__private::millis(interval),
                        })
                        .collect()
                }
                async fn run(task: String, args: Vec<u8>) -> std::result::Result<(), $crate::Error> {
                    let task = <<$ty as $crate::Scheduler>::Task as $crate::__private::Task>::from_name(&task)
                        .ok_or_else(|| $crate::Error::other(::std::format!("unknown task `{task}`")))?;
                    <$ty as $crate::Scheduler>::run(task, args).await
                }
            }

            $crate::wit::scheduler::export_scheduler! { Guest with_types_in $crate::wit::scheduler }
        };
    };
    (Storefront, $ty:ty) => {
        const _: () = {
            impl $crate::__private::Exported<$crate::__private::Storefront> for $ty {}

            struct Guest;

            impl $crate::wit::storefront::exports::thrustr::plugin::storefront::Guest for Guest {
                async fn get_games() -> std::result::Result<Vec<$crate::Game>, $crate::Error> {
                    <$ty as $crate::Storefront>::games().await
                }
                async fn get_game_versions(
                    game: $crate::Game,
                    version_path: Vec<String>,
                ) -> std::result::Result<Vec<$crate::GameVersion>, $crate::Error> {
                    <$ty as $crate::Storefront>::game_versions(game, version_path).await
                }
                async fn get_game_version_details(
                    game: $crate::Game,
                    version_path: Vec<String>,
                ) -> std::result::Result<$crate::GameVersionDetails, $crate::Error> {
                    <$ty as $crate::Storefront>::game_version_details(game, version_path).await
                }
                async fn download(
                    game: $crate::Game,
                    version_path: Vec<String>,
                    reporter: &$crate::Reporter,
                ) -> std::result::Result<(), $crate::Error> {
                    <$ty as $crate::Storefront>::download(game, version_path, reporter).await
                }
            }

            $crate::wit::storefront::export_storefront! { Guest with_types_in $crate::wit::storefront }
        };
    };
    ($other:ident, $ty:ty) => {
        compile_error!(concat!(
            "`#[pdk::export]` does not support trait `",
            stringify!($other),
            "`"
        ));
    };
}
