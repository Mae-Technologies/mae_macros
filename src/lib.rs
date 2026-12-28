//! Procedural macros for Mae-Technologies micro-services.
//!
//! This crate provides attribute and derive macros used across the Mae service
//! ecosystem to reduce boilerplate for Actix-Web app setup, Postgres repository
//! binding, and async integration testing.
//!
//! See the [Mae library](https://crates.io/crates/mae) for the runtime framework these
//! macros target. Macro expansion references `mae` types — add both crates to `Cargo.toml`.
//!
//! # Macros
//!
//! ## Attribute macros
//!
//! - [`run_app`] — rewrites an `async fn run(…)` stub into a complete Actix-Web
//!   server setup (session middleware, tracing, data extractors, listener binding).
//! - [`schema`] — binds a struct to a Postgres schema, injecting standard audit
//!   columns and deriving [`MaeRepo`] plus the required SQL helper types.
//! - [`schema_root`] — like [`schema`] but omits the `sys_client` foreign-key
//!   column; used for the root `sys_client` table itself.
//! - [`trx_schema`] — books post and edit. Emits `select`, `try_create`, and
//!   `try_edit`. Does not emit `insert`, `update`, or `delete`.
//! - [`mae_test`] — wraps an `async fn` test in a multi-threaded Tokio runtime,
//!   enforces Mae hygiene rules (no raw `.unwrap()`/`assert*!`), and supports
//!   optional docker-gating and teardown.
//!
//! ## Derive macros
//!
//! - [`MaeRepo`] — generates `InsertRow`, `UpdateRow`, `Field`, and `PatchField`
//!   types for a repository struct, wiring them to the `mae::repo` SQL layer.

#![deny(clippy::disallowed_methods)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(unsafe_op_in_unsafe_fn)]
#![allow(non_camel_case_types, nonstandard_style)]
extern crate proc_macro;

use proc_macro::TokenStream;
use quote::quote;
use syn::{
    Data::Struct,
    DataStruct, DeriveInput, Fields, Ident, ItemFn, LitStr, Token,
    parse::{Parse, ParseStream},
    parse_macro_input
};

mod bound_schema;
mod util;
use util::*;

/// Rewrites a single-statement function body into a full Actix-Web server setup.
///
/// Place `#[run_app]` on a function that contains exactly **one** expression
/// statement — typically the call chain that configures your Actix-Web
/// \[`App`\] routes (e.g. `.configure(routes::register)`). The macro wraps that
/// statement in a complete `async fn run<Context>(…)` that:
///
/// - Creates a Redis session store via `app::redis_session`.
/// - Attaches `TracingLogger`, session middleware, and standard `web::Data`
///   extractors (`PgPool`, `ApplicationBaseUrl`, `HmacSecret`, custom context).
/// - Binds the HTTP server to the supplied `TcpListener`.
///
/// # Required imports in calling code
///
/// The expanded code references types from `actix_web`, `actix_web::web`,
/// `actix_files`, `tracing_actix_web::TracingLogger`, `sqlx::PgPool`,
/// `secrecy::SecretString`, `tokio::net::TcpListener`, and the local `app`
/// module. Ensure these are in scope at the call site.
///
/// # Panics / compile errors
///
/// Emits a compile error if the annotated function body is empty (zero
/// statements).
///
/// # Example
///
/// ```rust,ignore
/// use mae_macros::run_app;
///
/// #[run_app]
/// pub fn configure_routes(cfg: &mut web::ServiceConfig) {
///     cfg.configure(routes::register)
/// }
/// ```
#[proc_macro_attribute]
pub fn run_app(_: TokenStream, input: TokenStream) -> TokenStream {
    let input_fn = parse_macro_input!(input as ItemFn);

    // Avoid indexing panic if the function body is empty.
    let fn_block = match input_fn.block.stmts.first() {
        Some(stmt) => stmt,
        None => {
            return syn::Error::new_spanned(
                &input_fn.sig.ident,
                "run_app requires at least one statement in the function body"
            )
            .to_compile_error()
            .into();
        }
    };

    quote! {
    async fn run<Context: Clone + Send + 'static>(
        listener: TcpListener,
        db_pool: PgPool,
        graph_pool: neo4rs::Graph,
        base_url: String,
        hmac_secret: SecretString,
        redis_uri: SecretString,
        custom_context: Context,
        allowed_origin: String
    ) -> Result<Server, anyhow::Error> {

      let redis_store = app::redis_session(redis_uri).await?;
         let server = HttpServer::new(move || {
             ActixWebApp::new()
                 .wrap(TracingLogger::default())
                .wrap(app::cors_middleware(allowed_origin.clone()))
                 .wrap(app::session_middleware(
                     hmac_secret.clone(),
                     redis_store.clone(),
                 ))
                .wrap(from_fn(get_session))
                .wrap(from_fn(get_context::<AppContext>))
                 .app_data(web::Data::new(ApplicationBaseUrl(base_url.clone())))
                 .app_data(web::Data::new(HmacSecret(hmac_secret.clone())))
                 .app_data(web::Data::new(db_pool.clone()))
                 .app_data(web::Data::new(graph_pool.clone()))
                 .app_data(web::Data::new(custom_context.clone()))
                 .service(mae::route::health::health)
                 .service(mae::route::health::health_pg)
                 .service(mae::route::health::health_neo)
                 .service(mae::route::version::version)
             .#fn_block
         })
         .listen(listener)?
         .run();
         Ok(server)
         }
         }
    .into()
}

/// Parsed arguments shared by `#[schema]` and `#[schema_root]`.
///
/// Expected form: `#[schema(CtxType, "schema_name")]`
#[doc(hidden)]
struct Args {
    ctx: Ident,
    schema: LitStr,
    _comma: Token![,]
}

#[doc(hidden)]
impl Parse for Args {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        Ok(Self { ctx: input.parse()?, _comma: input.parse()?, schema: input.parse()? })
    }
}

/// Binds a struct to a Postgres schema and injects standard Mae repository columns.
///
/// `#[schema(CtxType, "schema_name")]` transforms an annotated struct into a
/// full Mae repository struct by:
///
/// - Injecting standard audit columns: `id`, `sys_client`, `status`, `comment`,
///   `tags`, `sys_detail`, `created_by`, `updated_by`, `created_at`, `updated_at`.
/// - Deriving [`MaeRepo`], `sqlx::FromRow`, `serde::Serialize`, `serde::Deserialize`,
///   `Debug`, and `Clone`.
/// - Implementing `mae::repo::__private__::Build<CtxType, InsertRow, UpdateRow, Field, PatchField>`
///   with the given schema name returned from `Build::schema()`.
///
/// # Arguments
///
/// | Position | Type | Description |
/// |---|---|---|
/// | 1st | `Ident` | The context type used by the `mae::repo` build layer (e.g. `AppContext`) |
/// | 2nd | `LitStr` | Postgres schema name string (e.g. `"public"`) |
///
/// # Restrictions
///
/// - Must be applied to a struct with **named fields** only. Tuple structs and
///   enums produce a compile error.
/// - The struct must not already define the injected standard columns.
///
/// # Required imports in calling code
///
/// The generated code uses `mae::repo`, `sqlx`, `serde`, `chrono`, and
/// `serde_json`. These must be available in the calling crate.
///
/// # Example
///
/// ```rust,ignore
/// use mae_macros::schema;
///
/// #[schema(AppContext, "public")]
/// pub struct UserRepo {
///     pub username: String,
///     pub email: String,
/// }
/// // Expands to a struct with all standard Mae columns plus `username` and `email`.
/// // Also emits InsertRow, UpdateRow, Field, PatchField types in the same scope.
/// ```
#[proc_macro_attribute]
pub fn schema(args: TokenStream, input: TokenStream) -> TokenStream {
    bound_schema::expand_attr(
        args,
        input,
        true,
        false,
        "schema only works for structs with named fields"
    )
}

/// Like [`schema`] but omits the auto-injected `sys_client` field.
///
/// Use `#[schema_root]` for the `sys_client` table itself (or any root table
/// that has no foreign-key back to `sys_client`). All other behaviour is
/// identical to [`schema`]: standard audit columns are injected, [`MaeRepo`]
/// is derived, and `Build` is implemented.
///
/// # Arguments
///
/// Same as [`schema`]: `(CtxType, "schema_name")`.
///
/// # Restrictions
///
/// Must be applied to a struct with named fields only.
///
/// # Example
///
/// ```rust,ignore
/// use mae_macros::schema_root;
///
/// #[schema_root(AppContext, "public")]
/// pub struct SysClientRepo {
///     pub name: String,
/// }
/// // Like #[schema] but without the `sys_client: i32` field.
/// ```
#[proc_macro_attribute]
pub fn schema_root(args: TokenStream, input: TokenStream) -> TokenStream {
    bound_schema::expand_attr(
        args,
        input,
        false,
        false,
        "schema_root only works for structs with named fields"
    )
}

/// Books table. Same injected columns as [`schema`], including `sys_client`.
///
/// `#[trx_schema(CtxType, "schema_name")]` is the write path for a row that has
/// to move with the rest of a posting: the chart of accounts, the journal, the
/// general ledger, or a subledger. A setup screen, a catalog row, or a plain
/// read stays on [`schema`].
///
/// # What it emits
///
/// - `select` — `SELECT *` on the caller's pool. Login `app` and login `queue`
///   both use it. It does not call `confirm_ctx`.
/// - `select_as_queue` — the same statement as `select`. It does not check the
///   login. Use it when the context was already recorded as `queue`.
/// - `try_create` — insert one row inside one posting attempt.
/// - `try_edit` — update one row by id inside one posting attempt.
///
/// It does not emit `insert`, `update`, or `delete`. [`MaeRepo`] still
/// generates `InsertRow` and `UpdateRow`. Those are the arguments. They are
/// not write methods.
///
/// # How a write runs
///
/// Both write methods take `ctx: &CtxType`. The first line is
/// `mae::posting::confirm_ctx(ctx)?`. `ctx` is already a reference. Passing
/// `&&CtxType` does not compile against `confirm_ctx`. The function returns
/// before SQL unless that context was recorded with database login `queue`.
///
/// A refused login is `Err(ConfirmError)`. After the login check, the method
/// pushes one `PostingController` step and returns `Ok(PostingReport)`. A SQL
/// failure is still `Ok`. Read `success`, `failed_step`, `completed_steps`,
/// `fail_success`, and `errors`. `fail_success` is `1` when every undo
/// succeeded, `0` when nothing had to be undone, and `-1` when an undo failed.
///
/// Create inserts `created_by` from the session user and stores the new id on
/// the step. Edit reads the current row, updates `updated_by`, and keeps that
/// prior row for undo. A missing session user fails the step and writes
/// nothing.
///
/// # Undo
///
/// Undo is an `UPDATE`. It is never a `DELETE`.
///
/// Create's undo runs only when an id was stored. If the struct has a
/// `posting_status` field, undo sets that column to `reversed`. If it does
/// not, undo sets `status` to `deleted`.
///
/// Edit's undo writes the prior columns back over the row.
///
/// # Arguments
///
/// Same positions as [`schema`]: the context type, then the qualified table
/// name (`"app.journal"`). Named fields only. Do not redeclare the columns
/// [`schema`] injects.
///
/// The calling crate needs `mae` 0.5.1 or newer, because that release exports
/// `posting::confirm_ctx`. It also needs `sqlx` 0.9. The SQL is built as a
/// `String` and passed through `sqlx::AssertSqlSafe`.
///
/// # Example
///
/// ```rust,ignore
/// use mae_macros::trx_schema;
///
/// #[trx_schema(AppContext, "app.journal")]
/// pub struct Journal {
///     pub journal_date: chrono::NaiveDate,
///     pub posting_status: String,
/// }
/// // try_create(ctx, row) inserts. A later undo sets posting_status to reversed.
/// // try_edit(ctx, id, row) updates and can restore the prior row.
/// ```
#[proc_macro_attribute]
pub fn trx_schema(args: TokenStream, input: TokenStream) -> TokenStream {
    bound_schema::expand_attr(
        args,
        input,
        true,
        true,
        "trx_schema only works for structs with named fields"
    )
}

/// Derives the full Mae repository SQL helper types for a struct.
///
/// This derive macro is typically applied indirectly through [`schema`] or
/// [`schema_root`], but can be used directly on any struct with named fields.
///
/// It generates four items in the same scope as the annotated struct:
///
/// - **`InsertRow`** — a plain struct containing every non-`#[locked]`,
///   non-`#[update_only]` field. Used as the input type for SQL `INSERT`.
/// - **`UpdateRow`** — a struct where every non-`#[locked]`, non-`#[insert_only]`
///   field is wrapped in `Option<T>`. Only `Some` fields are included in the
///   generated `SET` clause.
/// - **`Field`** — an enum with one variant per struct field plus an `All`
///   variant. Implements `Display` (column name) and `ToSqlParts`.
/// - **`PatchField`** — a typed enum where each variant carries the field's
///   value. Used for partial updates and filter construction.
///
/// # Field attributes recognised by `MaeRepo`
///
/// | Attribute | Effect |
/// |---|---|
/// | `#[locked]` | Field excluded from both `InsertRow` and `UpdateRow` (server-managed columns like `id`, `created_at`) |
/// | `#[insert_only]` | Field excluded from `UpdateRow` only |
/// | `#[update_only]` | Field excluded from `InsertRow` only |
///
/// # Restrictions
///
/// - Only structs with named fields are supported; tuple structs and enums
///   produce a compile error.
///
/// # Example
///
/// ```rust,ignore
/// use mae_macros::MaeRepo;
///
/// #[derive(MaeRepo, Debug, Clone)]
/// pub struct MyRepo {
///     #[locked]
///     pub id: i32,
///     pub name: String,
///     pub value: i32,
/// }
/// // Generates: InsertRow { name, value }, UpdateRow { name: Option<String>, value: Option<i32> },
/// //            Field { All, id, name, value }, PatchField { name(String), value(i32) }
/// ```
#[doc(hidden)]
#[proc_macro_derive(MaeRepo, attributes(from_context, insert_only, update_only, locked))]
pub fn derive_mae_repo(item: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(item as DeriveInput);

    // Making sure it the derive macro is called on a struct;
    let _ = match &ast.data {
        Struct(DataStruct { fields: Fields::Named(fields), .. }) => &fields.named,
        _ => {
            return syn::Error::new_spanned(
                &ast.ident,
                "MaeRepo derive expects a struct with named fields"
            )
            .to_compile_error()
            .into();
        }
    };

    let (insert_row, _) = to_row(&ast, vec!["locked".into(), "update_only".into()]);
    let (update_row, _) = to_row(&ast, vec!["locked".into(), "insert_only".into()]);
    let (query_row, _) = to_query(&ast);
    let (repo_typed, _) = to_patches(&ast);
    let (repo_variant, _) = to_fields(&ast);

    quote! {
        #repo_variant
        #insert_row
        #update_row
        #repo_typed
        #query_row
    }
    .into()
}

// ── #[mae_test] attribute arguments ──────────────────────────────────────────

/// Parsed arguments for `#[mae_test(...)]`.
///
/// Supported forms:
/// - `#[mae_test]`                              — basic async test
/// - `#[mae_test(docker)]`                      — skip unless `MAE_TESTCONTAINERS=1` at compile time
/// - `#[mae_test(teardown = path::to::fn)]`     — call async teardown fn after the test body
/// - `#[mae_test(docker, teardown = path)]`     — both
struct MaeTestArgs {
    docker: bool,
    teardown: Option<syn::ExprPath>
}

impl Parse for MaeTestArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut docker = false;
        let mut teardown = None;

        while !input.is_empty() {
            let ident: syn::Ident = input.parse()?;
            match ident.to_string().as_str() {
                "docker" => docker = true,
                "teardown" => {
                    input.parse::<Token![=]>()?;
                    teardown = Some(input.parse::<syn::ExprPath>()?);
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        ident,
                        format!(
                            "unknown #[mae_test] argument: `{other}`; expected `docker` or `teardown = <path>`"
                        )
                    ));
                }
            }
            if input.peek(Token![,]) {
                let _: Token![,] = input.parse()?;
            }
        }

        Ok(Self { docker, teardown })
    }
}

/// `#[mae_test]` — the standard macro for async journey tests in Mae services.
///
/// # What it does
///
/// Wraps an `async fn` test in a dedicated multi-threaded Tokio runtime, enforces the
/// Mae test-hygiene rules (no raw `.unwrap()` / `.expect()` / `assert*!` in test bodies),
/// and optionally:
/// - gates the test on `MAE_TESTCONTAINERS=1` at compile time (`docker` flag)
/// - runs an async teardown function after the test body (`teardown = path` argument)
///
/// # Attributes
///
/// | Argument | Effect |
/// |---|---|
/// | _(none)_ | Basic multi-threaded async test |
/// | `docker` | Skips test unless compiled with `MAE_TESTCONTAINERS=1` |
/// | `teardown = crate::common::context::teardown` | Calls given async fn after test, even on panic |
///
/// # Examples
///
/// ```rust,ignore
/// use mae_macros::mae_test;
///
/// // Good: returns Result, uses `?` and `must::*` helpers
/// #[mae_test]
/// async fn journey_create_user() -> Result<(), anyhow::Error> {
///     let ctx = TestContext::new().await?;
///     let user = ctx.create_user("alice").await?;
///     must_eq(user.name, "alice");
///     Ok(())
/// }
///
/// // Docker-gated: only runs when MAE_TESTCONTAINERS=1 cargo test
/// #[mae_test(docker)]
/// async fn journey_with_postgres() -> Result<(), anyhow::Error> {
///     let ctx = TestContext::new().await?;
///     // ... test using real DB
///     Ok(())
/// }
///
/// // With explicit teardown
/// #[mae_test(teardown = crate::common::context::teardown)]
/// async fn journey_with_cleanup() -> Result<(), anyhow::Error> {
///     let ctx = TestContext::setup().await?;
///     ctx.do_work().await?;
///     Ok(())
/// }
///
/// // Bad: uses raw .unwrap() — compile error
/// #[mae_test]
/// async fn bad_test() {
///     let x: Option<i32> = None;
///     let _ = x.unwrap(); // ❌ compile error: forbidden
/// }
/// ```
#[proc_macro_attribute]
pub fn mae_test(attr: TokenStream, item: TokenStream) -> TokenStream {
    let MaeTestArgs { docker, teardown } = parse_macro_input!(attr as MaeTestArgs);

    let mut f = match syn::parse::<syn::ItemFn>(item) {
        Ok(f) => f,
        Err(_) => {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                "#[mae_test] can only be applied to a function"
            )
            .to_compile_error()
            .into();
        }
    };

    // Tests can't take arguments.
    if !f.sig.inputs.is_empty() {
        return syn::Error::new_spanned(
            &f.sig.inputs,
            "#[mae_test] test functions must not take arguments"
        )
        .to_compile_error()
        .into();
    }

    // Capture original body before rewriting.
    let orig_block = *f.block;

    // ---- Enforce: no assert*/unwrap/expect in the user's test body ----
    // (String-based scan; simple and effective for policy enforcement.)
    let body_s = quote::quote!(#orig_block).to_string();

    let forbidden = [
        ".expect",    // Result::expect / Option::expect
        ".unwrap",    // Result::unwrap / Option::unwrap
        "assert!",    // assert!
        "assert_eq!", // assert_eq!
        "assert_ne!"  // assert_ne!
    ];

    if forbidden.iter().any(|pat| body_s.contains(pat)) {
        return syn::Error::new_spanned(
            &orig_block,
            "#[mae_test] forbids assert*/unwrap/expect in test bodies; use must::* helpers or return Result and use `?`",
        )
        .to_compile_error()
        .into();
    }

    // Extract return type as a Type.
    let ret_ty: syn::Type = match &f.sig.output {
        syn::ReturnType::Default => syn::parse_quote!(()),
        syn::ReturnType::Type(_, ty) => (**ty).clone()
    };

    // ---- docker gate: skip unless MAE_TESTCONTAINERS=1 was set at compile time ----
    // Uses `option_env!` so the check is baked in at compile time; no runtime overhead.
    let docker_gate = if docker {
        // Generate early-return based on whether the function returns () or a Result/other type.
        let early_return: proc_macro2::TokenStream = match &f.sig.output {
            syn::ReturnType::Default => quote! { return; },
            syn::ReturnType::Type(..) => {
                // For Result<(), E> (the common case) this expands to Ok(()).
                // Requires the success type to implement Default; document this constraint.
                quote! { return ::core::result::Result::Ok(::core::default::Default::default()); }
            }
        };
        quote! {
            if ::std::option_env!("MAE_TESTCONTAINERS") != ::core::option::Option::Some("1") {
                // docker-gated test — recompile with `MAE_TESTCONTAINERS=1 cargo test` to run
                #early_return
            }
        }
    } else {
        quote! {}
    };

    // When docker + teardown share singleton containers, enter the refcount guard
    // before the user body so parallel tests do not tear down mid-flight siblings.
    let docker_guard_enter = if docker && teardown.is_some() {
        quote! {
            ::mae::testing::container::docker_test_guard_enter();
        }
    } else {
        quote! {}
    };

    // ---- optional teardown call ----
    let teardown_call = match teardown {
        Some(ref td_path) => quote! {
            let __teardown_result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                __mae_rt.block_on(async move {
                    #td_path().await;
                })
            }));
        },
        None => quote! {
            let __teardown_result: ::std::result::Result<(), Box<dyn ::std::any::Any + Send>> = Ok(());
        }
    };

    // Ensure the outer test function is synchronous; we drive an async block ourselves.
    f.sig.asyncness = None;

    // Outer test function gets ONLY #[test] (plus any attrs the user already had, e.g. #[ignore]).
    f.attrs.insert(0, syn::parse_quote!(#[test]));

    // Generate body.
    //
    // The inner `__mae_run_test` carries `#[allow(clippy::disallowed_methods,
    // clippy::expect_used)]` because it builds the Tokio runtime via the builder API which
    // requires `.build()` — a fallible operation we must handle; we do so with a match rather
    // than `.expect()`, but the allow covers any edge cases in generated code.
    *f.block = syn::parse_quote!({
        #[allow(clippy::disallowed_methods, clippy::expect_used)]
        fn __mae_run_test() -> #ret_ty {
            #docker_gate

            let __mae_rt = match ::tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt,) => rt,
                Err(e,) => panic!("failed to build tokio runtime for #[mae_test]: {e}"),
            };

            let __user_result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                __mae_rt.block_on(async move {
                    #docker_guard_enter
                    // run user test body
                    (async move #orig_block).await
                })
            }));

            // Always attempt teardown, even if the user body panicked.
            #teardown_call

            match (__user_result, __teardown_result) {
                (Ok(__ret), Ok(())) => __ret,

                // User panicked; teardown succeeded -> rethrow original panic
                (Err(__panic), Ok(())) => ::std::panic::resume_unwind(__panic),

                // User succeeded; teardown panicked -> surface teardown panic
                (Ok(_), Err(__panic)) => ::std::panic::resume_unwind(__panic),

                // Both panicked -> prefer original user panic (teardown panic would mask test failure)
                (Err(__panic), Err(_teardown_panic)) => ::std::panic::resume_unwind(__panic),
            }
        }

        __mae_run_test()
    });

    TokenStream::from(quote::quote!(#f))
}
