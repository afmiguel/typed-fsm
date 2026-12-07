//! The `state_machine!` macro's input, as its `macro_rules!` definition in
//! `typed-fsm` takes it:
//!
//! ```text
//! Name: Ident, Context: Type, Event: Type, [QueueCapacity: Expr,]
//! States: {
//!     State [{ field: Type, … }] => {
//!         [entry: |ctx| { … }]
//!         process: |ctx, evt| { … }
//!         [exit: |ctx| { … }]
//!     }, …
//! }
//! ```
//!
//! The keys can come in any order, and other keys are skipped, so macros
//! that wrap `state_machine!` and take more keys can be read too.

use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::token::Token;
use syn::{braced, Block, Expr, Ident, Token, Type};

mod kw {
    syn::custom_keyword!(entry);
    syn::custom_keyword!(process);
    syn::custom_keyword!(exit);
}

/// One `state_machine!` invocation.
pub struct Fsm {
    pub name: Ident,
    pub context: Type,
    pub states: Vec<State>,
}

pub struct State {
    pub name: Ident,
    pub fields: Vec<Field>,
    pub entry: Option<Hook>,
    pub process: Hook,
    pub exit: Option<Hook>,
}

impl State {
    pub fn hooks(&self) -> impl Iterator<Item = &Hook> {
        [self.entry.as_ref(), Some(&self.process), self.exit.as_ref()]
            .into_iter()
            .flatten()
    }
}

pub struct Field {
    pub name: Ident,
    pub ty: Type,
}

/// A lifecycle hook, `|ctx| { … }` or `|ctx, evt| { … }`.
pub struct Hook {
    /// The context parameter, then the event parameter if the hook takes one.
    pub params: Vec<Ident>,
    pub body: Block,
}

impl Parse for Fsm {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let (mut name, mut context, mut states) = (None, None, None);
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![:]>()?;
            if key == "Name" {
                name = Some(input.parse()?);
            } else if key == "Context" {
                context = Some(input.parse()?);
            } else if key == "States" {
                let content;
                braced!(content in input);
                states = Some(Punctuated::<State, Token![,]>::parse_terminated(&content)?);
            } else if input.fork().parse::<Type>().is_ok() {
                input.parse::<Type>()?;
            } else {
                input.parse::<Expr>()?;
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        let missing = |key| input.error(format!("expected a `{key}:` key"));
        Ok(Fsm {
            name: name.ok_or_else(|| missing("Name"))?,
            context: context.ok_or_else(|| missing("Context"))?,
            states: states
                .ok_or_else(|| missing("States"))?
                .into_iter()
                .collect(),
        })
    }
}

impl Parse for State {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name = input.parse()?;
        let mut fields = Vec::new();
        if input.peek(syn::token::Brace) {
            let content;
            braced!(content in input);
            fields = Punctuated::<Field, Token![,]>::parse_terminated(&content)?
                .into_iter()
                .collect();
        }
        input.parse::<Token![=>]>()?;
        let content;
        braced!(content in input);
        let entry = optional_hook::<kw::entry>(&content)?;
        content.parse::<kw::process>()?;
        content.parse::<Token![:]>()?;
        let process = hook(&content, true)?;
        let exit = optional_hook::<kw::exit>(&content)?;
        Ok(State {
            name,
            fields,
            entry,
            process,
            exit,
        })
    }
}

/// An optional `keyword: |ctx| { … }` hook.
fn optional_hook<K: Parse + Token>(input: ParseStream) -> syn::Result<Option<Hook>> {
    if !K::peek(input.cursor()) {
        return Ok(None);
    }
    input.parse::<K>()?;
    input.parse::<Token![:]>()?;
    hook(input, false).map(Some)
}

/// `|ctx| { … }`, or `|ctx, evt| { … }` for a hook that takes the event.
fn hook(input: ParseStream, takes_event: bool) -> syn::Result<Hook> {
    input.parse::<Token![|]>()?;
    let mut params = vec![input.parse()?];
    if takes_event {
        input.parse::<Token![,]>()?;
        params.push(input.parse()?);
    }
    input.parse::<Token![|]>()?;
    Ok(Hook {
        params,
        body: input.parse()?,
    })
}

impl Parse for Field {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name = input.parse()?;
        input.parse::<Token![:]>()?;
        let ty = input.parse()?;
        Ok(Field { name, ty })
    }
}
