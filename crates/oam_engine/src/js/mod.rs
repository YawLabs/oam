//! `oam_engine::js`: the one place a native op meets the JS engine.
//!
//! An op written against this module names no `v8` item: it takes the three
//! callback parameters under the aliases below, wraps them in a [`Call`], and
//! reads its arguments, throws and returns through that. The aliases still
//! spell rusty_v8's callback shape -- `v8::Function::new` takes a zero-sized
//! fn ITEM whose signature is exactly `for<'s, 'i> Fn(&mut PinScope<'s, 'i>,
//! FunctionCallbackArguments<'s>, ReturnValue<'s, Value>)` -- so an op stays
//! such an item and binds exactly as before; no trampoline, no table of fn
//! pointers.
//!
//! The facade is thin on purpose: every method is the statement the op used
//! to write by hand, with the same coercions in the same order. It grows one
//! caller at a time -- a method lands in the PR that converts its first op
//! (clippy `-D warnings` rejects a facade item nobody calls).
//!
//! Converting an op:
//! * Name `'s` on the op (`fn op<'s>(scope: &mut Scope<'s, '_>, args:
//!   Args<'s>, rv: Rv<'s>)`) so [`Call::new`] can tie the three together.
//! * Keep the original statement order. Extraction is per call, never eager,
//!   so an op that coerced argument 2 before argument 0 still does: each
//!   `ToString` / `ToBoolean` can run user JS (a getter, a `toString`), and
//!   that order is observable.
//! * [`Call::ret_str`] unwraps the string allocation, as every op did with
//!   `v8::String::new(..).unwrap()`. An op that left the return value unset
//!   on a failed allocation needs its own, separately named method.
//! * `throw_type_error` throws a TypeError. Some ops throw a plain `Error`
//!   (`core_runtime!` in ops.rs); that stays a distinct facade call when
//!   those ops convert, never folded into this one.

/// The scope an op runs in.
pub(crate) type Scope<'s, 'i> = v8::PinScope<'s, 'i>;
/// The arguments an op was called with.
pub(crate) type Args<'s> = v8::FunctionCallbackArguments<'s>;
/// The slot an op's result goes in.
pub(crate) type Rv<'s> = v8::ReturnValue<'s, v8::Value>;

/// One native call: its scope, arguments and return slot.
pub(crate) struct Call<'a, 's, 'i> {
    scope: &'a mut Scope<'s, 'i>,
    args: Args<'s>,
    rv: Rv<'s>,
}

impl<'a, 's, 'i> Call<'a, 's, 'i> {
    pub(crate) fn new(scope: &'a mut Scope<'s, 'i>, args: Args<'s>, rv: Rv<'s>) -> Self {
        Self { scope, args, rv }
    }

    /// Argument `index` through ToString; `None` for null or undefined (see
    /// [`arg_string`]).
    pub(crate) fn string(&mut self, index: i32) -> Option<String> {
        arg_string(self.scope, &self.args, index)
    }

    /// Argument `index` through ToBoolean (a missing argument is `false`).
    pub(crate) fn boolean(&mut self, index: i32) -> bool {
        self.args.get(index).boolean_value(self.scope)
    }

    /// Throw a TypeError carrying `message`.
    pub(crate) fn throw_type_error(&mut self, message: &str) {
        throw_type_error(self.scope, message);
    }

    /// Return the string `s`.
    pub(crate) fn ret_str(&mut self, s: &str) {
        let s = v8::String::new(self.scope, s).unwrap();
        self.rv.set(s.into());
    }

    /// Return `null`.
    pub(crate) fn ret_null(&mut self) {
        self.rv.set_null();
    }
}

// The free helpers below predate the facade; ops not yet converted still
// call them (node_ops re-exports both under their old paths).

pub(crate) fn throw_type_error(scope: &mut Scope<'_, '_>, message: &str) {
    let message = v8::String::new(scope, message).unwrap();
    let exception = v8::Exception::type_error(scope, message);
    scope.throw_exception(exception);
}

pub(crate) fn arg_string(scope: &mut Scope<'_, '_>, args: &Args<'_>, index: i32) -> Option<String> {
    let value = args.get(index);
    // A missing arg is `undefined`; v8's ToString would coerce that (and
    // `null`) to the literal "undefined"/"null", silently turning an absent
    // optional string into a present-but-bogus value. Treat null/undefined as
    // absent so optional args are truly `None`. (This coercion is what tripped
    // tls.connect's client-auth path -- a no-cert connection arrived as
    // Some("undefined") and failed `no private key found in client key PEM`.)
    if value.is_null_or_undefined() {
        return None;
    }
    value
        .to_string(scope)
        .map(|s| s.to_rust_string_lossy(scope))
}
