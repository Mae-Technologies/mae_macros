//! Shared expansion for `#[schema]`, `#[schema_root]`, and `#[trx_schema]`.
//!
//! The injected columns and the `MaeRepo` derive live in [`repo_struct`]. Both
//! attribute macros call it. `include_sys_client` is the only difference between
//! `#[schema]` and `#[schema_root]`.

use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Data::Struct, DataStruct, DeriveInput, Fields::Named, FieldsNamed, Ident, LitStr, Token,
    punctuated::Punctuated
};

use crate::Args;

pub(crate) fn expand_attr(
    args: TokenStream,
    input: TokenStream,
    include_sys_client: bool,
    books: bool,
    not_struct: &'static str
) -> TokenStream {
    let args = match syn::parse::<Args>(args) {
        Ok(args) => args,
        Err(err) => return err.to_compile_error().into()
    };
    let ast = match syn::parse::<DeriveInput>(input) {
        Ok(ast) => ast,
        Err(err) => return err.to_compile_error().into()
    };
    match expand_bound(&args.ctx, &args.schema, include_sys_client, books, &ast, not_struct) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into()
    }
}

pub(crate) fn expand_bound(
    ctx: &Ident,
    schema: &LitStr,
    include_sys_client: bool,
    books: bool,
    ast: &DeriveInput,
    not_struct: &'static str
) -> syn::Result<proc_macro2::TokenStream> {
    let fields = named_fields(ast, not_struct)?;
    let repo = repo_struct(ctx, schema, include_sys_client, ast, fields, !books);
    if !books {
        return Ok(repo);
    }
    let books_api = books_api(ctx, schema, ast);
    Ok(quote! {
        #repo
        #books_api
    })
}

fn named_fields<'a>(
    ast: &'a DeriveInput,
    not_struct: &'static str
) -> syn::Result<&'a Punctuated<syn::Field, Token![,]>> {
    match ast.data {
        Struct(DataStruct { fields: Named(FieldsNamed { ref named, .. }), .. }) => Ok(named),
        _ => Err(syn::Error::new_spanned(&ast.ident, not_struct))
    }
}

/// One quote site for the columns `#[schema]` and `#[schema_root]` share.
///
/// `with_build` emits `impl Build`. `#[trx_schema]` passes false so `insert`,
/// `update`, and `delete` are not available on the struct.
fn repo_struct(
    ctx: &Ident,
    schema: &LitStr,
    include_sys_client: bool,
    ast: &DeriveInput,
    fields: &Punctuated<syn::Field, Token![,]>,
    with_build: bool
) -> proc_macro2::TokenStream {
    let repo_ident = &ast.ident;
    let repo_attrs = &ast.attrs;
    let params = fields.iter().map(|field| {
        let name = &field.ident;
        let ty = &field.ty;
        let attrs = &field.attrs;
        quote! {
            #(#attrs)*
            pub #name: #ty
        }
    });
    let sys_client = if include_sys_client {
        quote! {
            #[insert_only]
            pub sys_client: i32,
        }
    } else {
        quote! {}
    };
    let build = if with_build {
        quote! {
            impl mae::repo::__private__::Build<#ctx, InsertRow, UpdateRow, Field, PatchField> for #repo_ident {
                fn schema() -> String {
                    #schema.to_string()
                }
            }
        }
    } else {
        quote! {}
    };
    quote! {
        #(#repo_attrs)*
        #[derive(mae::repo::macros::MaeRepo, Debug, sqlx::FromRow, serde::Serialize, serde::Deserialize, Clone)]
        pub struct #repo_ident {
            #[locked]
            pub id: i32,
            #sys_client
            pub status: mae::repo::default::DomainStatus,
            #(#params,)*
            pub comment: Option<String>,
            #[sqlx(json)]
            pub tags: serde_json::Value,
            #[sqlx(json)]
            pub sys_detail: serde_json::Value,
            #[locked]
            pub created_by: i32,
            #[locked]
            pub updated_by: i32,
            #[locked]
            pub created_at: chrono::DateTime<chrono::Utc>,
            #[locked]
            pub updated_at: chrono::DateTime<chrono::Utc>,
        }
        #build
    }
}

fn field_named(ast: &DeriveInput, name: &str) -> bool {
    let Ok(fields) = named_fields(ast, "named") else {
        return false;
    };
    fields.iter().any(|field| field.ident.as_ref().is_some_and(|ident| ident == name))
}

fn books_api(ctx: &Ident, schema: &LitStr, ast: &DeriveInput) -> proc_macro2::TokenStream {
    let repo_ident = &ast.ident;
    let create_step = format_ident!("{repo_ident}TryCreateStep");
    let create_details = format_ident!("{repo_ident}TryCreateDetails");
    let edit_step = format_ident!("{repo_ident}TryEditStep");
    let edit_details = format_ident!("{repo_ident}TryEditDetails");
    let restore_cols = restore_columns(ast);
    let restore_fields =
        restore_cols.iter().map(|name| format_ident!("{name}")).collect::<Vec<_>>();
    let create_undo_sql = if field_named(ast, "posting_status") {
        quote! {
            let sql = format!(
                "UPDATE {} SET posting_status = 'reversed' WHERE id = $1",
                #schema
            );
        }
    } else {
        quote! {
            let sql = format!(
                "UPDATE {} SET status = 'deleted' WHERE id = $1",
                #schema
            );
        }
    };
    quote! {
        struct #create_details {
            row: InsertRow,
            written_id: Option<i32>,
        }

        struct #create_step<#ctx> {
            ctx: #ctx,
        }

        impl<#ctx> mae::posting::PostingStep<#create_details> for #create_step<#ctx>
        where
            #ctx: mae::context::ContextAccessor + Send,
        {
            fn name(&self) -> &str {
                "try_create"
            }

            fn execute<'a>(
                &'a mut self,
                posting: &'a mut mae::posting::PostingContext<#create_details>,
            ) -> mae::posting::BoxFuture<'a, ::core::result::Result<mae::posting::StepOutcome, mae::posting::PostingError>> {
                Box::pin(async move {
                    let user_id = match mae::context::ContextAccessor::session_user(&self.ctx) {
                        Some(id) => id,
                        None => {
                            return Err(mae::posting::PostingError::new("missing session user"));
                        }
                    };
                    let row = posting.write_details.row.clone();
                    let (mut cols, bind_idx) = mae::repo::__private__::ToSqlParts::to_sql_parts(&row);
                    let Some(mut idxs) = bind_idx else {
                        return Err(mae::posting::PostingError::new("insert row has no bindings"));
                    };
                    cols.push("created_by".to_string());
                    idxs.push(format!("${}", idxs.len() + 1));
                    let sql = format!(
                        "INSERT INTO {} ({}) VALUES ({}) RETURNING id",
                        #schema,
                        cols.join(", "),
                        idxs.join(", ")
                    );
                    let mut args = sqlx::postgres::PgArguments::default();
                    mae::repo::__private__::BindArgs::bind(&row, &mut args);
                    if let Err(err) = sqlx::Arguments::add(&mut args, user_id) {
                        return Err(mae::posting::PostingError::new(err.to_string()));
                    }
                    let pool = mae::context::ContextAccessor::pg_context(&self.ctx).db_pool.clone();
                    let inserted = match sqlx::query_with(sqlx::AssertSqlSafe(sql), args).fetch_one(pool.as_ref()).await {
                        Ok(inserted) => inserted,
                        Err(err) => return Err(mae::posting::PostingError::new(err.to_string())),
                    };
                    let id: i32 = match inserted.try_get("id") {
                        Ok(id) => id,
                        Err(err) => return Err(mae::posting::PostingError::new(err.to_string())),
                    };
                    posting.write_details.written_id = Some(id);
                    Ok(mae::posting::StepOutcome::Completed)
                })
            }

            fn undo<'a>(
                &'a mut self,
                posting: &'a mut mae::posting::PostingContext<#create_details>,
            ) -> mae::posting::BoxFuture<'a, ::core::result::Result<(), mae::posting::PostingError>> {
                Box::pin(async move {
                    let Some(id) = posting.write_details.written_id else {
                        return Ok(());
                    };
                    #create_undo_sql
                    let pool = mae::context::ContextAccessor::pg_context(&self.ctx).db_pool.clone();
                    if let Err(err) = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(id).execute(pool.as_ref()).await {
                        return Err(mae::posting::PostingError::new(err.to_string()));
                    }
                    Ok(())
                })
            }
        }

        struct #edit_details {
            id: i32,
            row: UpdateRow,
            prior: Option<#repo_ident>,
        }

        struct #edit_step<#ctx> {
            ctx: #ctx,
        }

        impl<#ctx> mae::posting::PostingStep<#edit_details> for #edit_step<#ctx>
        where
            #ctx: mae::context::ContextAccessor + Send,
        {
            fn name(&self) -> &str {
                "try_edit"
            }

            fn execute<'a>(
                &'a mut self,
                posting: &'a mut mae::posting::PostingContext<#edit_details>,
            ) -> mae::posting::BoxFuture<'a, ::core::result::Result<mae::posting::StepOutcome, mae::posting::PostingError>> {
                Box::pin(async move {
                    let user_id = match mae::context::ContextAccessor::session_user(&self.ctx) {
                        Some(id) => id,
                        None => {
                            return Err(mae::posting::PostingError::new("missing session user"));
                        }
                    };
                    let id = posting.write_details.id;
                    let pool = mae::context::ContextAccessor::pg_context(&self.ctx).db_pool.clone();
                    let read_sql = format!("SELECT * FROM {} WHERE id = $1", #schema);
                    let prior = match sqlx::query_as::<_, #repo_ident>(sqlx::AssertSqlSafe(read_sql))
                        .bind(id)
                        .fetch_optional(pool.as_ref())
                        .await
                    {
                        Ok(prior) => prior,
                        Err(err) => return Err(mae::posting::PostingError::new(err.to_string())),
                    };
                    let row = posting.write_details.row.clone();
                    let (mut cols, bind_idx) = mae::repo::__private__::ToSqlParts::to_sql_parts(&row);
                    let Some(mut idxs) = bind_idx else {
                        return Err(mae::posting::PostingError::new("edit row has no bindings"));
                    };
                    cols.push("updated_by".to_string());
                    idxs.push(format!("${}", idxs.len() + 1));
                    let set_list = cols
                        .iter()
                        .zip(idxs.iter())
                        .map(|(col, placeholder)| format!("{col} = {placeholder}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let id_placeholder = format!("${}", idxs.len() + 1);
                    let sql = format!(
                        "UPDATE {} SET {} WHERE id = {}",
                        #schema, set_list, id_placeholder
                    );
                    let mut args = sqlx::postgres::PgArguments::default();
                    mae::repo::__private__::BindArgs::bind(&row, &mut args);
                    if let Err(err) = sqlx::Arguments::add(&mut args, user_id) {
                        return Err(mae::posting::PostingError::new(err.to_string()));
                    }
                    if let Err(err) = sqlx::Arguments::add(&mut args, id) {
                        return Err(mae::posting::PostingError::new(err.to_string()));
                    }
                    if let Err(err) = sqlx::query_with(sqlx::AssertSqlSafe(sql), args).execute(pool.as_ref()).await {
                        return Err(mae::posting::PostingError::new(err.to_string()));
                    }
                    posting.write_details.prior = prior;
                    Ok(mae::posting::StepOutcome::Completed)
                })
            }

            fn undo<'a>(
                &'a mut self,
                posting: &'a mut mae::posting::PostingContext<#edit_details>,
            ) -> mae::posting::BoxFuture<'a, ::core::result::Result<(), mae::posting::PostingError>> {
                Box::pin(async move {
                    let Some(prior) = posting.write_details.prior.clone() else {
                        return Ok(());
                    };
                    let id = posting.write_details.id;
                    let cols = [#(#restore_cols),*];
                    let set_list = cols
                        .iter()
                        .enumerate()
                        .map(|(i, col)| format!("{col} = ${}", i + 2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!("UPDATE {} SET {} WHERE id = $1", #schema, set_list);
                    let pool = mae::context::ContextAccessor::pg_context(&self.ctx).db_pool.clone();
                    let query = sqlx::query(sqlx::AssertSqlSafe(sql))
                        .bind(id)
                        #(.bind(&prior.#restore_fields))*;
                    if let Err(err) = query.execute(pool.as_ref()).await {
                        return Err(mae::posting::PostingError::new(err.to_string()));
                    }
                    Ok(())
                })
            }
        }

        impl #repo_ident {
            /// Read on the caller's login. `app` and `queue` both use this. It does not confirm a write.
            pub async fn select(
                ctx: &#ctx,
            ) -> ::core::result::Result<Vec<Self>, sqlx::Error>
            where
                #ctx: mae::context::ContextAccessor,
            {
                let sql = format!("SELECT * FROM {}", #schema);
                let pool = mae::context::ContextAccessor::pg_context(ctx).db_pool.clone();
                sqlx::query_as::<_, Self>(sqlx::AssertSqlSafe(sql)).fetch_all(pool.as_ref()).await
            }

            /// Read on a context recorded as the `queue` login. Same statement as [`select`](Self::select).
            pub async fn select_as_queue(
                ctx: &#ctx,
            ) -> ::core::result::Result<Vec<Self>, sqlx::Error>
            where
                #ctx: mae::context::ContextAccessor,
            {
                Self::select(ctx).await
            }

            /// Insert one row inside a posting attempt. The first line refuses any login other than `queue`.
            pub async fn try_create(
                ctx: &#ctx,
                row: InsertRow,
            ) -> ::core::result::Result<mae::posting::PostingReport, mae::posting::ConfirmError>
            where
                #ctx: ::core::clone::Clone + mae::context::ContextAccessor,
            {
                mae::posting::confirm_ctx(ctx)?;
                let mut posting = mae::posting::PostingContext::new(#create_details {
                    row,
                    written_id: None,
                });
                let mut controller = mae::posting::PostingController::new();
                controller.push_step(#create_step { ctx: ctx.clone() });
                Ok(controller.attempt(&mut posting).await)
            }

            /// Update one row inside a posting attempt. The first line refuses any login other than `queue`.
            pub async fn try_edit(
                ctx: &#ctx,
                id: i32,
                row: UpdateRow,
            ) -> ::core::result::Result<mae::posting::PostingReport, mae::posting::ConfirmError>
            where
                #ctx: ::core::clone::Clone + mae::context::ContextAccessor,
            {
                mae::posting::confirm_ctx(ctx)?;
                let mut posting = mae::posting::PostingContext::new(#edit_details {
                    id,
                    row,
                    prior: None,
                });
                let mut controller = mae::posting::PostingController::new();
                controller.push_step(#edit_step { ctx: ctx.clone() });
                Ok(controller.attempt(&mut posting).await)
            }
        }
    }
}

fn restore_columns(ast: &DeriveInput) -> Vec<String> {
    let mut cols = vec!["sys_client".to_string(), "status".to_string()];
    if let Ok(fields) = named_fields(ast, "named") {
        for field in fields {
            if let Some(name) = &field.ident {
                cols.push(name.to_string());
            }
        }
    }
    for name in
        ["comment", "tags", "sys_detail", "created_by", "updated_by", "created_at", "updated_at"]
    {
        cols.push(name.to_string());
    }
    cols
}

#[cfg(test)]
mod tests {
    use super::expand_bound;
    use syn::DeriveInput;

    fn expanded(source: &str, include_sys_client: bool, books: bool) -> Result<String, String> {
        let ast: DeriveInput = syn::parse_str(source).map_err(|err| err.to_string())?;
        let ctx: syn::Ident = syn::parse_str("AppContext").map_err(|err| err.to_string())?;
        let schema: syn::LitStr = syn::parse_str("\"paystub\"").map_err(|err| err.to_string())?;
        let tokens = expand_bound(&ctx, &schema, include_sys_client, books, &ast, "named fields")
            .map_err(|err| err.to_string())?;
        Ok(tokens.to_string())
    }

    #[test]
    fn schema_and_schema_root_share_one_column_list() -> Result<(), String> {
        let with_client = expanded("struct Item { pub name: String }", true, false)?;
        let root = expanded("struct Item { pub name: String }", false, false)?;
        for needle in ["pub comment", "pub status", "pub updated_at", "fn schema"] {
            if !with_client.contains(needle) || !root.contains(needle) {
                return Err(format!("shared column missing: {needle}"));
            }
        }
        if !with_client.contains("sys_client") {
            return Err("schema omitted sys_client".to_string());
        }
        if root.contains("sys_client") {
            return Err("schema_root injected sys_client".to_string());
        }
        Ok(())
    }

    #[test]
    fn trx_schema_confirms_then_attempts_and_hides_writes() -> Result<(), String> {
        let text = expanded("struct Item { pub name: String }", true, true)?;
        for needle in ["fn select", "fn try_create", "fn try_edit", "fn select_as_queue"] {
            if !text.contains(needle) {
                return Err(format!("missing {needle}"));
            }
        }
        for hidden in ["fn insert", "fn update", "fn delete", "fn schema"] {
            if text.contains(hidden) {
                return Err(format!("emitted {hidden}"));
            }
        }
        let confirm = text.find("confirm_ctx").ok_or("missing confirm_ctx")?;
        let attempt = text.find("PostingController").ok_or("missing PostingController")?;
        if confirm > attempt {
            return Err("confirm_ctx is after PostingController".to_string());
        }
        if !text.contains("try_create") || !text.contains("try_edit") {
            return Err("step name is missing".to_string());
        }
        if text.contains("DELETE") {
            return Err("undo used DELETE".to_string());
        }
        if !text.contains("status = 'deleted'") {
            return Err("a table without posting_status must undo by status".to_string());
        }
        if text.contains("posting_status = 'reversed'") {
            return Err("emitted posting_status undo without that column".to_string());
        }
        let posted =
            expanded("struct Item { pub name: String, pub posting_status: String }", true, true)?;
        if !posted.contains("posting_status = 'reversed'") {
            return Err("posting_status undo missing".to_string());
        }
        Ok(())
    }
}
