//! Proc-macros for the wpdm workspace.

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ItemFn};

/// Logs a function's wall-clock execution time through `tracing::info!`
/// when it returns. Place it on top of any function item:
///
/// ```ignore
/// #[timed]
/// pub fn decode_wallpaper(path: &Path) -> anyhow::Result<(Vec<u8>, u32, u32)> { ... }
/// ```
///
/// The function's name, visibility, and signature are preserved for
/// callers. The log fires on **every** exit path of the function — normal
/// returns, early `return`s, `?` short-circuits, and unwinding panics —
/// via a drop guard initialized before the body runs.
#[proc_macro_attribute]
pub fn timed(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);

    let vis = func.vis;
    let sig = func.sig;
    let block = func.block;
    let name = sig.ident.to_string();

    quote! {
        #vis #sig {
            #vis struct __WpdmTimedGuard {
                start: ::std::time::Instant,
                tag: &'static str,
            }
            impl ::std::ops::Drop for __WpdmTimedGuard {
                fn drop(&mut self) {
                    ::tracing::info!(
                        "timed[{}] finished in {:?}",
                        self.tag,
                        self.start.elapsed()
                    );
                }
            }
            let __wpdm_timed_guard = __WpdmTimedGuard {
                start: ::std::time::Instant::now(),
                tag: #name,
            };
            #block
        }
    }
    .into()
}
