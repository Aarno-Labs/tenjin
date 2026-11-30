//! This module implements the translation of functions in C.

use super::*;
use c2rust_ast_builder::CaptureBy;
use failure::format_err;
use proc_macro2::{TokenStream, TokenTree};

impl<'c> Translation<'c> {
    /// Explicit guidance takes precedence over automatic system bindings.
    pub(crate) fn libc_guidance_requires_fallback(&self) -> bool {
        let mut guidance = self.parsed_guidance.borrow_mut();
        for (&id, name) in &self.libc_replacements.functions {
            let CDeclKind::Function { parameters, .. } = &self.ast_context[id].kind else {
                continue;
            };
            if guidance.query_fn_return_type(name).is_some()
                || guidance.ffi_conversions.contains_key(name)
                || parameters
                    .iter()
                    .any(|&id| guidance.query_decl_type(self, id).is_some())
            {
                return true;
            }
        }
        for &id in &self.libc_replacements.stat_records {
            let CDeclKind::Struct {
                name: Some(name),
                fields: Some(fields),
                ..
            } = &self.ast_context[id].kind
            else {
                continue;
            };
            for &field in fields {
                let CDeclKind::Field {
                    name: field_name, ..
                } = &self.ast_context[field].kind
                else {
                    continue;
                };
                if guidance
                    .query_field_type(self, name, field, field_name)
                    .is_some()
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn convert_function(
        &self,
        ctx: ExprContext,
        decl_id: CDeclId,
        span: Span,
        is_global: bool,
        is_inline: bool,
        is_inline_externally_visible: bool,
        is_extern: bool,
        typ: CTypeId,
        name: &str,
        parameters: &[CDeclId],
        body: Option<CStmtId>,
        attrs: &IndexSet<c_ast::Attribute>,
    ) -> TranslationResult<ConvertedDecl> {
        let new_name = &self
            .renamer
            .borrow()
            .get(&decl_id)
            .expect("Functions should already be renamed");

        if self.cio_replacements.functions.contains_key(&decl_id) {
            // Calls and function references bind directly to xj_cio. The
            // shared c_abi module owns adapters, so no declaration is emitted.
            self.use_crate(ExternCrate::XjCio);
            return Ok(ConvertedDecl::NoItem);
        }

        if let Some(libc_name) = self.libc_replacements.functions.get(&decl_id) {
            return self.convert_libc_stat_function(span, typ, new_name, libc_name, parameters);
        }

        if self.import_simd_function(new_name)? {
            return Ok(ConvertedDecl::NoItem);
        }

        let (ret, is_variadic): (Option<CQualTypeId>, bool) =
            match self.ast_context.resolve_type(typ).kind {
                CTypeKind::Function(ret, _, is_var, is_noreturn, _) => {
                    (if is_noreturn { None } else { Some(ret) }, is_var)
                }
                ref k => {
                    return Err(format_err!(
                        "Type of function {:?} was not a function type, got {:?}",
                        decl_id,
                        k
                    )
                    .into());
                }
            };

        let mut args: Vec<(CDeclId, String, CQualTypeId)> = vec![];
        for param_id in parameters {
            if let CDeclKind::Variable { ref ident, typ, .. } =
                self.ast_context.index(*param_id).kind
            {
                args.push((*param_id, ident.clone(), typ))
            } else {
                return Err(TranslationError::generic(
                    "Parameter is not variable declaration",
                ));
            }
        }

        let is_main = self.ast_context.c_main == Some(decl_id);

        let converted_function = self.convert_function_inner(
            ctx,
            span,
            is_global,
            is_inline,
            is_inline_externally_visible,
            is_main,
            is_variadic,
            is_extern,
            new_name,
            name,
            &args,
            ret,
            body,
            attrs,
        );

        converted_function.or_else(|e| match self.tcfg.replace_unsupported_decls {
            ReplaceMode::Extern if body.is_none() => self.convert_function_inner(
                ctx,
                span,
                is_global,
                false,
                false,
                is_main,
                is_variadic,
                is_extern,
                new_name,
                name,
                &args,
                ret,
                None,
                attrs,
            ),
            _ => Err(e),
        })
    }

    /// Keep the translated C signature, including unsigned `char`, while
    /// forwarding to libc. Keeping the original name also lets later Tenjin
    /// passes recognize stat calls. C function references point at this adapter
    /// and therefore have exactly the same type as direct calls.
    fn convert_libc_stat_function(
        &self,
        span: Span,
        typ: CTypeId,
        name: &str,
        libc_name: &str,
        parameters: &[CDeclId],
    ) -> TranslationResult<ConvertedDecl> {
        let CTypeKind::Function(return_type, _, false, false, _) =
            self.ast_context.resolve_type(typ).kind
        else {
            return Err(TranslationError::generic("Invalid libc adapter signature"));
        };
        let return_type = self.convert_type(return_type.ctype)?;
        let name = Ident::new(name, span);
        let libc_name = Ident::new(libc_name, span);
        let mut arguments = Vec::new();
        let mut values = Vec::new();
        for (i, id) in parameters.iter().enumerate() {
            let CDeclKind::Variable { typ, .. } = self.ast_context[*id].kind else {
                return Err(TranslationError::generic("Invalid libc adapter parameter"));
            };
            let ty = self.convert_type(typ.ctype)?;
            let argument = Ident::new(&format!("arg{i}"), span);
            arguments.push(quote::quote!(#argument: #ty));
            values.push(quote::quote!(#argument as _));
        }
        let item: Item = syn::parse2(quote::quote! {
            pub unsafe extern "C" fn #name(#(#arguments),*) -> #return_type {
                unsafe { ::libc::#libc_name(#(#values),*) as #return_type }
            }
        })
        .map_err(|error| format_err!("Invalid libc adapter: {}", error))?;
        self.use_crate(ExternCrate::Libc);
        Ok(ConvertedDecl::Item(Box::new(item)))
    }

    fn convert_function_inner(
        &self,
        ctx: ExprContext,
        span: Span,
        is_global: bool,
        is_inline: bool,
        is_inline_externally_visible: bool,
        is_main: bool,
        is_variadic: bool,
        is_extern: bool,
        new_name: &str,
        name: &str,
        arguments: &[(CDeclId, String, CQualTypeId)],
        return_type: Option<CQualTypeId>,
        body: Option<CStmtId>,
        attrs: &IndexSet<c_ast::Attribute>,
    ) -> TranslationResult<ConvertedDecl> {
        self.function_context.borrow_mut().enter_new(name);

        if let Some(body) = body {
            self.collect_function_statics_to_hoist(body);
        }

        self.with_scope(|| {
            let mut args: Vec<FnArg> = vec![];

            // handle regular (non-variadic) arguments
            for &(decl_id, ref var, typ) in arguments.iter() {
                // XREF:fn_parameter_guided
                let guided_type = self
                    .parsed_guidance
                    .borrow_mut()
                    .query_decl_type(self, decl_id);
                // XREF:guided_mutbl_fn_param
                let guided_mutbl = self.parsed_guidance.borrow().query_decl_mut(self, decl_id);
                let ConvertedFunctionParam { ty, mutbl } =
                    self.convert_function_param(ctx, typ, &guided_type, guided_mutbl)?;

                let pat = if var.is_empty() {
                    mk().wild_pat()
                } else {
                    // extern function declarations don't support/require mut patterns
                    let mutbl = if body.is_none() {
                        Mutability::Immutable
                    } else {
                        mutbl
                    };

                    let new_var = self
                        .renamer
                        .borrow_mut()
                        .insert(decl_id, var.as_str(), Namespaces::values())
                        .unwrap_or_else(|| {
                            panic!(
                                "Failed to insert argument '{}' while converting '{}'",
                                var, name
                            )
                        });

                    mk().set_mutbl(mutbl).ident_pat(new_var)
                };

                args.push(mk().arg(ty, pat))
            }

            let variadic = if is_variadic {
                // function definitions
                let mut builder = mk();
                let arg_va_list_name = if let Some(body_id) = body {
                    // FIXME: detect mutability requirements.
                    builder = builder.set_mutbl(Mutability::Mutable);
                    Some(self.register_va_decls(body_id))
                } else {
                    None
                };

                Some(builder.variadic_arg(arg_va_list_name))
            } else {
                None
            };

            let ret = self.convert_function_return_type(name, return_type)?;

            let decl = mk().fn_decl(new_name, args, variadic, ret);

            if let Some(body) = body {
                // Translating an actual function

                let ret = match return_type {
                    Some(return_type) => {
                        let ret_type_id: CTypeId =
                            self.ast_context.resolve_type_id(return_type.ctype);
                        if let CTypeKind::Void = self.ast_context.index(ret_type_id).kind {
                            cfg::ImplicitReturnType::Void
                        } else if is_main {
                            cfg::ImplicitReturnType::Main
                        } else {
                            cfg::ImplicitReturnType::NoImplicitReturnType
                        }
                    }
                    _ => cfg::ImplicitReturnType::Void,
                };

                let mut body_stmts = vec![];
                for &(_, _, typ) in arguments {
                    body_stmts.append(&mut self.compute_variable_array_sizes(ctx, typ.ctype)?);
                }

                let body_ids = match self.ast_context.index(body).kind {
                    CStmtKind::Compound(ref stmts) => stmts,
                    _ => panic!("function body expects to be a compound statement"),
                };
                let mut converted_body =
                    self.convert_block_with_scope(ctx, name, body_ids, return_type, ret)?;
                strip_tail_return(&mut converted_body);

                // If `alloca` was used in the function body, include a variable to hold the
                // allocations.
                if let Some(alloca_allocations_name) = self
                    .function_context
                    .borrow_mut()
                    .alloca_allocations_name
                    .take()
                {
                    // let mut c2rust_alloca_allocations: Vec<Vec<u8>> = Vec::new();
                    let inner_vec = mk().path_ty(vec![mk().path_segment_with_args(
                        "Vec",
                        mk().angle_bracketed_args(vec![mk().ident_ty("u8")]),
                    )]);
                    let outer_vec = mk().path_ty(vec![mk().path_segment_with_args(
                        "Vec",
                        mk().angle_bracketed_args(vec![inner_vec]),
                    )]);
                    let alloca_allocations_stmt = mk().local_stmt(Box::new(mk().local(
                        mk().mutbl().ident_pat(alloca_allocations_name),
                        Some(outer_vec),
                        Some(mk().call_expr(mk().path_expr(vec!["Vec", "new"]), vec![])),
                    )));

                    body_stmts.push(alloca_allocations_stmt);
                }

                body_stmts.append(&mut converted_body);
                let mut block = stmts_block(body_stmts);
                if let Some(span) = self.get_span(SomeId::Stmt(body)) {
                    block.set_span(span);
                }

                // Functions that produce an externally-visible, unmangled symbol;
                // these are the ones that would otherwise carry `#[no_mangle]` /
                // `#[export_name]` (see `mk_linkage`).
                let is_exported_symbol =
                    is_global && (!is_inline || is_inline_externally_visible);

                // If we've been given guidance about what constitutes the public API of the
                // code we're translating, we can use it to refine what functions are marked `extern`.
                // Some common types like `String` and `Vec` are not FFI-safe.
                // Variadic functions must be marked `extern "C"` (or extern "C-unwind").
                let fn_needs_abi_preservation = is_variadic ||
                    if let Some(api) = &self.parsed_guidance.borrow().public_api {
                        api.contains(name)
                    } else {
                        // By default, all non-static functions might be externally visible.
                        true
                    };

                // XREF:ffi_export_wrapper
                // Rather than placing `extern "C"` + `#[no_mangle]`/`#[export_name]`
                // directly on the translated function, we keep the function itself a
                // plain Rust `fn` and emit a separate C-ABI shim (collected into a
                // dedicated `xj_ffi` submodule during final assembly) that exports the
                // original symbol and forwards to the real function. This lets the real
                // function's signature evolve away from the C ABI while still exposing
                // the expected symbol. Variadic functions can't be forwarded this way,
                // so they keep the old in-place scheme.
                let has_ffi_guidance = self
                    .parsed_guidance
                    .borrow()
                    .ffi_conversions
                    .contains_key(name);
                let needs_ffi_wrapper = is_exported_symbol
                    && !is_main
                    && !is_variadic
                    && has_ffi_guidance;

                if needs_ffi_wrapper && !fn_needs_abi_preservation {
                    log::warn!(
                        "Function {} has FFI-wrapper guidance but is marked as non-API. An FFI wrapper will be generated anyway.",
                        name
                    );
                }

                // Only add linkage attributes if the function is `extern`
                let mut mk_ = if is_main {
                    // Cross-check this function as if it was called `main`
                    // FIXME: pass in a vector of NestedMetaItem elements,
                    // but strings have to do for now
                    self.mk_cross_check(mk(), vec!["entry(djb2=\"main\")", "exit(djb2=\"main\")"])
                } else if needs_ffi_wrapper {
                    // The exported C symbol is provided by the `xj_ffi` shim emitted
                    // below, so the function itself is just a (public) Rust fn.
                    mk().pub_()
                } else if is_exported_symbol {
                    mk_linkage(false, new_name, name, self.tcfg.edition).pub_()
                } else if self.cur_file.get().is_some() {
                    mk().pub_()
                } else {
                    mk()
                };

                if fn_needs_abi_preservation && !is_main && !needs_ffi_wrapper {
                    mk_ = mk_.extern_("C");
                }

                // In Edition2024, `unsafe_op_in_unsafe_fn` is deny-by-default so we emit an allow pragma
                // to silence warnings. Was this overridden by the `--deny_unsafe_op_in_unsafe_fn` flag?
                if self.tcfg.deny_unsafe_op_in_unsafe_fn {
                    mk_ = mk_.deny_unsafe_op_in_unsafe_fn();
                }

                for attr in attrs {
                    mk_ = match attr {
                        c_ast::Attribute::AlwaysInline => mk_.call_attr("inline", vec!["always"]),
                        c_ast::Attribute::Cold => mk_.single_attr("cold"),
                        c_ast::Attribute::NoInline => mk_.call_attr("inline", vec!["never"]),
                        _ => continue,
                    };
                }

                // If this function is just a regular inline
                if is_inline && !attrs.contains(&c_ast::Attribute::AlwaysInline) {
                    mk_ = mk_.single_attr("inline");

                    // * In C99, a function defined inline will never, and a function defined extern
                    //   inline will always, emit an externally visible function.
                    // * If a non-static function is declared inline, then it must be defined in the
                    //   same translation unit. The inline definition that does not use extern is
                    //   not externally visible and does not prevent other translation units from
                    //   defining the same function. This makes the inline keyword an alternative to
                    //   static for defining functions inside header files, which may be included in
                    //   multiple translation units of the same program.
                    // * always_inline implies inline -
                    //   https://gcc.gnu.org/ml/gcc-help/2007-01/msg00051.html
                    //   even if the `inline` keyword isn't present
                    // * gnu_inline instead applies gnu89 rules. extern inline will not emit an
                    //   externally visible function.
                    if is_global && is_extern && !attrs.contains(&c_ast::Attribute::GnuInline) {
                        self.use_feature("linkage");
                        // ensures that public inlined rust function can be used in other modules
                        mk_ = mk_.str_attr("linkage", "external");
                    }
                    // NOTE: it does not seem necessary to have an else branch here that
                    // specifies internal linkage in all other cases due to name mangling by rustc.
                }

                let fn_item = mk_.span(span).unsafe_().fn_item(decl, block);

                if needs_ffi_wrapper {
                    // XREF:ffi_export_wrapper
                    self.ffi_wrappers
                        .borrow_mut()
                        .push(self.generate_ffi_wrapper(
                            span,
                            new_name,
                            name,
                            arguments,
                            return_type,
                        )?)
                }

                Ok(ConvertedDecl::Item(fn_item))
            } else {
                // Translating an extern function declaration
                let mut mk_ = mk_linkage(true, new_name, name, self.tcfg.edition).span(span);

                // When putting extern fns into submodules, they need to be public to be accessible
                if self.tcfg.reorganize_definitions {
                    mk_ = mk_.pub_();
                };

                for attr in attrs {
                    mk_ = match attr {
                        c_ast::Attribute::Alias(aliasee) => mk_.str_attr("link_name", aliasee),
                        _ => continue,
                    };
                }

                let mk_ = mk_.unsafety(extern_block_unsafety(self.tcfg.edition));
                let function_decl = mk_.fn_foreign_item(decl);

                Ok(ConvertedDecl::ForeignItem(function_decl))
            }
        })
    }

    fn convert_function_param(
        &self,
        ctx: ExprContext,
        typ: CQualTypeId,
        guided_type: &Option<GuidedType>,
        guided_mutbl: Option<Mutability>,
    ) -> TranslationResult<ConvertedFunctionParam> {
        if self.ast_context.is_va_list(typ.ctype) {
            self.use_feature("c_variadic");
            let mutbl = typ.mutability();
            let ty = mk().abs_path_ty(vec!["core", "ffi", "VaList"]);
            return Ok(ConvertedFunctionParam { mutbl, ty });
        }

        self.convert_variable(ctx, None, typ, guided_type, guided_mutbl)
            .map(|ConvertedVariable { ty, mutbl, .. }| ConvertedFunctionParam { ty, mutbl })
    }

    pub fn convert_function_call(
        &self,
        mut ctx: ExprContext,
        func_id: CExprId,
        args: &[CExprId],
        call_expr_ty: CQualTypeId,
        override_ty: Option<CQualTypeId>,
    ) -> TranslationResult<WithStmts<Box<Expr>>> {
        let fn_ty = self
            .ast_context
            .get_pointee_qual_type(
                self.ast_context
                    .index_unwrap_parens(func_id)
                    .kind
                    .get_type()
                    .ok_or_else(|| format_err!("Invalid callee expression {:?}", func_id))?,
            )
            .map(|ty| &self.ast_context.resolve_type(ty.ctype).kind);
        let is_variadic = match fn_ty {
            Some(CTypeKind::Function(_, _, is_variadic, _, _)) => *is_variadic,
            _ => false,
        };

        let mut arg_tys = if let Some(CDeclKind::Function { parameters, .. }) =
            self.ast_context.fn_declref_decl(func_id)
        {
            self.ast_context.tys_of_params(parameters)
        } else {
            None
        };

        let func = match self.ast_context.index_unwrap_parens(func_id).kind {
            // Direct function call
            CExprKind::ImplicitCast(_, fexp, CastKind::FunctionToPointerDecay, _, _)
            // Only a direct function call with pointer decay if the
            // callee is a declref
            if matches!(self.ast_context.index_unwrap_parens(fexp).kind, CExprKind::DeclRef(..)) =>
                {
                    self.convert_expr(ctx.used(), fexp, None)?
                }

            // Builtin function call
            CExprKind::ImplicitCast(_, fexp, CastKind::BuiltinFnToFnPtr, _, _) => {
                return self.convert_builtin(ctx, fexp, args);
            }

            // Function pointer call
            _ => {
                let callee = self.convert_expr(ctx.used(), func_id, None)?;
                let make_fn_ty = |ret_ty: Box<Type>| {
                    let ret_ty = match *ret_ty {
                        Type::Tuple(TypeTuple { elems: ref v, .. }) if v.is_empty() => ReturnType::Default,
                        _ => ReturnType::Type(Default::default(), ret_ty),
                    };
                    let bare_ty = (
                        vec![mk().bare_arg(mk().infer_ty(), None::<Box<Ident>>); args.len()],
                        None::<BareVariadic>,
                        ret_ty
                    );
                    mk().barefn_ty(bare_ty)
                };
                match fn_ty {
                    Some(CTypeKind::Function(ret_ty, _, _, _, false)) => {
                        // K&R function pointer without arguments
                        let ret_ty = self.convert_type(ret_ty.ctype)?;
                        let target_ty = make_fn_ty(ret_ty);
                        callee.map(|fn_ptr| {
                            let fn_ptr = unwrap_function_pointer(fn_ptr);
                            transmute_expr(mk().infer_ty(), target_ty, fn_ptr)
                        }).set_unsafe()
                    }
                    None => {
                        // We have to infer the return type from our expression type
                        let ret_ty = self.convert_type(call_expr_ty.ctype)?;
                        let target_ty = make_fn_ty(ret_ty);
                        callee.map(|fn_ptr| {
                            transmute_expr(mk().infer_ty(), target_ty, fn_ptr)
                        }).set_unsafe()
                    }
                    Some(CTypeKind::Function(_, ty_arg_tys, ..)) => {
                        arg_tys = Some(ty_arg_tys.clone());
                        // Normal function pointer
                        callee.map(unwrap_function_pointer)
                    }
                    Some(_) => panic!(
                        "function pointer did not point to CTYpeKind::Function: \
                        {fn_ty:?}"
                    ),
                }
            }
        };

        let arg_guidances: Option<Vec<Option<tenjin::GuidedType>>> =
            self.get_callee_function_arg_guidances(func_id);

        let call = func.and_then_try(|func| {
            // We want to decay refs only when function is variadic
            ctx.decay_ref = DecayRef::from(is_variadic);

            let callee = match self.ast_context[self.c_strip_implicit_casts(func_id)].kind {
                CExprKind::DeclRef(_, id, _) => Some(id),
                _ => None,
            };
            self.convert_call(
                callee,
                call_expr_ty,
                func,
                ctx,
                args,
                arg_tys.as_deref(),
                override_ty,
                is_variadic,
                arg_guidances,
            )
        })?;

        Ok(self.convert_side_effects_expr(
            ctx,
            call,
            "Function call expression is not supposed to be used",
        ))
    }

    /// Variant of `convert_exprs` for the arguments of a function call.
    /// Accounts for differences in translation for arguments, and for varargs where only a prefix
    /// of the expression types are known.
    #[allow(clippy::vec_box/*, reason = "not worth a substantial refactor"*/)]
    pub fn convert_call_args(
        &self,
        ctx: ExprContext,
        exprs: &[CExprId],
        arg_tys: Option<&[CQualTypeId]>,
        is_variadic: bool,
        arg_guidances: Option<Vec<Option<tenjin::GuidedType>>>,
    ) -> TranslationResult<WithStmts<Vec<Box<Expr>>>> {
        let arg_tys = if let Some(arg_tys) = arg_tys {
            if !is_variadic {
                assert!(arg_tys.len() == exprs.len());
            }

            arg_tys
        } else {
            &[]
        };

        let guidance_for = |n: usize| match &arg_guidances {
            None => None,
            Some(guidances) => guidances.get(n).unwrap_or(&None).clone(),
        };

        exprs
            .iter()
            .enumerate()
            .map(|(n, arg)| {
                let guided_type = guidance_for(n);
                let res_ws_expr =
                    self.convert_call_arg(ctx, *arg, arg_tys.get(n).copied(), &guided_type);
                res_ws_expr.map(|ws_expr| {
                    ws_expr.map(|expr| self.coerce_borrow_guided(expr, *arg, &guided_type))
                })
            })
            .collect()
    }

    /// Wrapper around `convert_expr` for the arguments of a function call.
    pub fn convert_call_arg(
        &self,
        ctx: ExprContext,
        expr_id: CExprId,
        override_ty: Option<CQualTypeId>,
        guided_ty: &Option<tenjin::GuidedType>,
    ) -> TranslationResult<WithStmts<Box<Expr>>> {
        let mut val;

        if (self
            .ast_context
            .index_unwrap_parens(expr_id)
            .kind
            .get_qual_type())
        .is_some_and(|qtype| self.ast_context.is_va_list(qtype.ctype))
        {
            // No `override_ty` to avoid unwanted casting.
            val = self.convert_expr(ctx, expr_id, None)?;
            val = val.map(|val| mk_va_list_copy(self.tcfg.edition, val));
        } else {
            val = self
                .convert_expr_with_guided_coercion(ctx, expr_id, override_ty, guided_ty)?
                .map(|e| self.try_guided_type_repair(e, guided_ty));
        }

        Ok(val)
    }

    /// Translates the C main function.
    ///
    /// Translating main requires us to wrap the C implementation to
    /// a helper that can be called from a generated main function in
    /// Rust.
    pub fn convert_main(&self, main_id: CDeclId) -> TranslationResult<Box<Item>> {
        if let CDeclKind::Function {
            ref parameters,
            typ,
            ..
        } = self.ast_context.index(main_id).kind
        {
            let ret: CTypeKind = match self.ast_context.resolve_type(typ).kind {
                CTypeKind::Function(ret, _, _, _, _) => {
                    self.ast_context.resolve_type(ret.ctype).kind.clone()
                }
                ref k => {
                    return Err(format_err!(
                        "Type of main function {:?} was not a function type, got {:?}",
                        main_id,
                        k
                    )
                    .into())
                }
            };

            let main_fn_name = self
                .renamer
                .borrow()
                .get(&main_id)
                .expect("Could not find main function in renamer");

            let exitcode = mk().path_ty(vec!["ExitCode"]);
            let decl = mk().fn_decl(
                "main",
                vec![],
                None,
                ReturnType::Type(Default::default(), exitcode),
            );

            let main_fn = mk().path_expr(vec![main_fn_name]);

            let args_fn = mk().abs_path_expr(vec!["std", "env", "args"]);
            let vars_fn = mk().abs_path_expr(vec!["std", "env", "vars"]);

            let no_args: Vec<Box<Expr>> = vec![];

            let mut stmts: Vec<Stmt> = vec![];
            let mut main_args: Vec<Box<Expr>> = vec![];

            let n = parameters.len();

            if n >= 2 {
                // `argv` and `argc`

                let argc_ty: Box<Type> = match self.ast_context.index(parameters[0]).kind {
                    CDeclKind::Variable { ref typ, .. } => self.convert_type(typ.ctype),
                    _ => Err(TranslationError::generic(
                        "Cannot find type of 'argc' argument in main function",
                    )),
                }?;
                let argv_ty: Box<Type> = match self.ast_context.index(parameters[1]).kind {
                    CDeclKind::Variable { ref typ, .. } => self.convert_type(typ.ctype),
                    _ => Err(TranslationError::generic(
                        "Cannot find type of 'argv' argument in main function",
                    )),
                }?;

                let guided_argv_type = self
                    .parsed_guidance
                    .borrow_mut()
                    .query_decl_type(self, parameters[1])
                    .filter(|gt| {
                        tenjin::try_type_vec_of(gt.strip_refs())
                            .or_else(|| tenjin::type_of_slice_ref(&gt.parsed))
                            .and_then(tenjin::type_get_bare_path)
                            .is_some_and(|path| {
                                tenjin::is_path_exactly_1(path, "ZString")
                                    || (path.segments.len() == 2
                                        && path.segments[0].ident == "xj_zstr"
                                        && path.segments[1].ident == "ZString")
                            })
                    });

                if let Some(guided_argv_type) = guided_argv_type {
                    self.use_crate(ExternCrate::XjZstr);
                    let element_type = tenjin::try_type_vec_of(guided_argv_type.strip_refs())
                        .or_else(|| tenjin::type_of_slice_ref(&guided_argv_type.parsed))
                        .unwrap();
                    if tenjin::type_is_exactly_1_path(element_type, "ZString") {
                        self.with_cur_file_item_store(|store| {
                            store.add_use(true, vec!["xj_zstr".into()], "ZString");
                        });
                    }

                    // Keep owned strings alive when argv is a borrowed slice or vector.
                    let ty = mk().path_ty(vec![mk().path_segment_with_args(
                        "Vec",
                        mk().angle_bracketed_args(vec![mk().path_ty(vec!["xj_zstr", "ZString"])]),
                    )]);
                    let map_arg = mk().closure_expr(
                        CaptureBy::Ref,
                        Movability::Movable,
                        vec![mk().ident_pat("arg")],
                        ReturnType::Default,
                        mk().call_expr(
                            mk().path_expr(vec!["xj_zstr", "ZString", "new"]),
                            vec![mk().method_call_expr(
                                mk().ident_expr("arg"),
                                "into_encoded_bytes",
                                vec![],
                            )],
                        ),
                    );
                    let init = mk().method_chain_expr(
                        mk().call_expr(mk().abs_path_expr(vec!["std", "env", "args_os"]), vec![]),
                        vec![
                            (mk().path_segment("map"), vec![map_arg]),
                            (mk().path_segment("collect"), vec![]),
                        ],
                    );
                    let mutability = if guided_argv_type.is_exclusive_borrow() {
                        Mutability::Mutable
                    } else {
                        Mutability::Immutable
                    };
                    stmts.push(mk().local_stmt(Box::new(mk().local(
                        mk().set_mutbl(mutability).ident_pat("args_zstrings"),
                        Some(ty),
                        Some(init),
                    ))));

                    // Unlike the raw-pointer argv, this vector has no null sentinel.
                    let args = mk().ident_expr("args_zstrings");
                    let argc_expr = mk().method_call_expr(args.clone(), "len", no_args.clone());
                    let argv = if guided_argv_type.is_borrow() {
                        mk().set_mutbl(mutability).borrow_expr(args)
                    } else {
                        args
                    };

                    stmts.push(mk().local_stmt(Box::new(mk().local(
                        mk().ident_pat("argc"),
                        None,
                        Some(mk().cast_expr(argc_expr, argc_ty)),
                    ))));

                    stmts.push(mk().local_stmt(Box::new(mk().local(
                        mk().ident_pat("argv"),
                        Some(Box::new(guided_argv_type.parsed)),
                        Some(argv),
                    ))));
                } else {
                    stmts.push(mk().local_stmt(Box::new({
                        // ty = Vec<Vec<u8>>
                        let ty = mk().path_ty(vec![mk().path_segment_with_args(
                            "Vec",
                            mk().angle_bracketed_args(vec![mk().path_ty(vec![mk()
                                .path_segment_with_args(
                                    "Vec",
                                    mk().angle_bracketed_args(vec![mk().ident_ty("u8")]),
                                )])]),
                        )]);
                        // map_arg = |arg| {
                        //     (::std::ffi::CString::new(arg))
                        //         .expect("Failed to convert argument into CString.")
                        //         .into_bytes_with_nul()
                        // }
                        let cstring_call = mk().call_expr(
                            // TODO(kkysen) change `"std"` to `"alloc"` after `#![feature(alloc_c_string)]` is stabilized in `1.63.0`
                            mk().abs_path_expr(vec!["std", "ffi", "CString", "new"]),
                            vec![mk().path_expr(vec!["arg"])],
                        );
                        let expect_arg = mk().lit_expr("Failed to convert argument into CString.");
                        let map_arg = mk().closure_expr(
                            CaptureBy::Ref,
                            Movability::Movable,
                            vec![mk().ident_pat("arg")],
                            ReturnType::Default,
                            mk().method_chain_expr(
                                cstring_call,
                                vec![
                                    (mk().path_segment("expect"), vec![expect_arg]),
                                    (mk().path_segment("into_bytes_with_nul"), vec![]),
                                ],
                            ),
                        );
                        // init = args_fn
                        //     .map(map_arg)
                        //     .collect();
                        let init = mk().method_chain_expr(
                            mk().call_expr(args_fn, vec![]),
                            vec![
                                (mk().path_segment("map"), vec![map_arg]),
                                (mk().path_segment("collect"), vec![]),
                            ],
                        );
                        mk().local(mk().mutbl().ident_pat("args_strings"), Some(ty), Some(init))
                    })));

                    stmts.push(mk().local_stmt(Box::new({
                        // ty = Vec<*mut ::core::ffi::c_char>
                        let ty = mk().path_ty(vec![mk().path_segment_with_args(
                            "Vec",
                            mk().angle_bracketed_args(vec![mk()
                                .mutbl()
                                .ptr_ty(mk().abs_path_ty(vec!["core", "ffi", "c_char"]))]),
                        )]);
                        // map_arg = |arg| arg.as_mut_ptr() as *mut ::core::ffi::c_char
                        let map_arg = mk().closure_expr(
                            CaptureBy::Ref,
                            Movability::Movable,
                            vec![mk().ident_pat("arg")],
                            ReturnType::Default,
                            mk().cast_expr(
                                mk().method_call_expr(mk().ident_expr("arg"), "as_mut_ptr", vec![]),
                                mk().mutbl()
                                    .ptr_ty(mk().abs_path_ty(vec!["core", "ffi", "c_char"])),
                            ),
                        );
                        // chain_arg = ::core::iter::once(::core::ptr::null_mut())
                        let chain_arg = mk().call_expr(
                            mk().abs_path_expr(vec!["core", "iter", "once"]),
                            vec![mk().call_expr(
                                mk().abs_path_expr(vec!["core", "ptr", "null_mut"]),
                                vec![],
                            )],
                        );
                        // init = args_strings
                        //     .iter_mut()
                        //     .map(map_arg)
                        //     .chain(chain_arg)
                        //     .collect()
                        let init = mk().method_chain_expr(
                            mk().ident_expr("args_strings"),
                            vec![
                                (mk().path_segment("iter_mut"), vec![]),
                                (mk().path_segment("map"), vec![map_arg]),
                                (mk().path_segment("chain"), vec![chain_arg]),
                                (mk().path_segment("collect"), vec![]),
                            ],
                        );
                        mk().local(mk().mutbl().ident_pat("args_ptrs"), Some(ty), Some(init))
                    })));

                    let args = mk().ident_expr("args_ptrs");
                    let argc_expr = mk().binary_expr(
                        BinOp::Sub(Default::default()),
                        mk().method_call_expr(args.clone(), "len", no_args.clone()),
                        mk().lit_expr(mk().int_lit(1, "")),
                    );
                    let argv = mk().method_call_expr(args, "as_mut_ptr", no_args.clone());

                    stmts.push(mk().local_stmt(Box::new(mk().local(
                        mk().ident_pat("argc"),
                        None,
                        Some(mk().cast_expr(argc_expr, argc_ty)),
                    ))));

                    stmts.push(mk().local_stmt(Box::new(mk().local(
                        mk().ident_pat("argv"),
                        None,
                        Some(mk().cast_expr(argv, argv_ty)),
                    ))));
                }

                main_args.push(mk().ident_expr("argc"));
                main_args.push(mk().ident_expr("argv"));
            }

            if n >= 3 {
                // non-standard `envp`

                stmts.push(mk().local_stmt(Box::new(mk().local(
                    mk().mutbl().ident_pat("vars"),
                    Some(mk().path_ty(vec![mk().path_segment_with_args(
                        "Vec",
                        mk().angle_bracketed_args(vec![
                            mk().mutbl().ptr_ty(mk().abs_path_ty(vec!["core", "ffi", "c_char"])),
                        ]),
                    )])),
                    Some(mk().call_expr(mk().path_expr(vec!["Vec", "new"]), vec![])),
                ))));
                let var_name_ident = mk().ident("var_name");
                let var_value_ident = mk().ident("var_value");
                stmts.push(mk().semi_stmt(mk().for_expr(
                    mk().tuple_pat(vec![
                        mk().ident_pat("var_name"),
                        mk().ident_pat("var_value"),
                    ]),
                    mk().call_expr(vars_fn, vec![]),
                    mk().block(vec![
                        mk().local_stmt(Box::new(
                            mk().local(
                                mk().ident_pat("var"),
                                Some(mk().path_ty(vec!["String"])),
                                Some(
                                    mk().mac_expr(
                                        mk().mac(
                                            mk().path(vec!["format"]),
                                            vec![
                                                TokenTree::Literal(
                                                    proc_macro2::Literal::string("{}={}"),
                                                ),
                                                TokenTree::Punct(Punct::new(
                                                    ',',
                                                    proc_macro2::Spacing::Alone,
                                                )),
                                                TokenTree::Ident(var_name_ident),
                                                TokenTree::Punct(Punct::new(
                                                    ',',
                                                    proc_macro2::Spacing::Alone,
                                                )),
                                                TokenTree::Ident(var_value_ident),
                                            ]
                                            .into_iter()
                                            .collect::<TokenStream>(),
                                            MacroDelimiter::Paren(Default::default()),
                                        ),
                                    ),
                                ),
                            ),
                        )),
                        mk().semi_stmt(mk().method_call_expr(
                            mk().path_expr(vec!["vars"]),
                            "push",
                            vec![mk().method_call_expr(
                                mk().method_call_expr(
                                    mk().call_expr(
                                        mk().abs_path_expr(vec![
                                            // TODO(kkysen) change `"std"` to `"alloc"` after `#![feature(alloc_c_string)]` is stabilized in `1.63.0`
                                            "std", "ffi", "CString", "new",
                                        ]),
                                        vec![mk().path_expr(vec!["var"])],
                                    ),
                                    "expect",
                                    vec![mk().lit_expr(
                                    "Failed to convert environment variable into CString."
                                )],
                                ),
                                "into_raw",
                                vec![],
                            )],
                        )),
                    ]),
                    None as Option<Ident>,
                )));
                stmts.push(mk().semi_stmt(mk().method_call_expr(
                    mk().path_expr(vec!["vars"]),
                    "push",
                    vec![
                        mk().call_expr(mk().abs_path_expr(vec!["core", "ptr", "null_mut"]), vec![]),
                    ],
                )));

                let envp_ty: Box<Type> = match self.ast_context.index(parameters[2]).kind {
                    CDeclKind::Variable { ref typ, .. } => self.convert_type(typ.ctype),
                    _ => Err(TranslationError::generic(
                        "Cannot find type of 'envp' argument in main function",
                    )),
                }?;

                let envp = mk().method_call_expr(mk().ident_expr("vars"), "as_mut_ptr", no_args);

                main_args.push(mk().cast_expr(envp, envp_ty));
            }

            // Check `main` has the right form
            if n != 0 && n != 2 && n != 3 {
                return Err(format_err!(
                    "Main function should have 0, 2, or 3 parameters, not {}.",
                    n
                )
                .into());
            };

            self.with_cur_file_item_store(|item_store| {
                item_store.add_use(true, vec!["std".into(), "process".into()], "ExitCode");
            });

            if let CTypeKind::Void = ret {
                let call_main = mk().call_expr(main_fn, main_args);
                stmts.push(mk().expr_stmt(mk().unsafe_block_expr(vec![mk().expr_stmt(call_main)])));

                let exit_succ = mk().path_expr(vec!["ExitCode", "SUCCESS"]);

                stmts.push(mk().expr_stmt(exit_succ));
            } else {
                let main_result_casted =
                    mk().cast_expr(mk().call_expr(main_fn, main_args), mk().path_ty(vec!["u8"]));

                let exit_fn = mk().path_expr(vec!["ExitCode", "from"]);
                let call_exit = mk().call_expr(exit_fn, vec![main_result_casted]);
                let unsafe_block = vec![mk().expr_stmt(call_exit)];

                stmts.push(mk().expr_stmt(mk().unsafe_block_expr(unsafe_block)));
            };

            let block = mk().block(stmts);
            let main_attributes = self.mk_cross_check(mk(), vec!["none"]);
            Ok(main_attributes.pub_().fn_item(decl, block))
        } else {
            Err(TranslationError::generic(
                "Cannot translate non-function main entry point",
            ))
        }
    }
}

struct ConvertedFunctionParam {
    ty: Box<Type>,
    mutbl: Mutability,
}
