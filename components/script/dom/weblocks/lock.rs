/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::WebLocksBinding::{LockMethods, LockMode};
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;

/// <https://w3c.github.io/web-locks/#api-lock>
#[dom_struct]
pub(crate) struct Lock {
    reflector_: Reflector,
    /// <https://w3c.github.io/web-locks/#lock-concept-name>
    name: DOMString,
    /// <https://w3c.github.io/web-locks/#lock-concept-mode>
    mode: LockMode,
}

impl Lock {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        name: DOMString,
        mode: LockMode,
    ) -> DomRoot<Lock> {
        reflect_dom_object(
            cx,
            Box::new(Lock {
                reflector_: Reflector::new(),
                name,
                mode,
            }),
            global,
        )
    }
}

impl LockMethods<crate::DomTypeHolder> for Lock {
    /// <https://w3c.github.io/web-locks/#dom-lock-name>
    fn Name(&self) -> DOMString {
        self.name.clone()
    }

    /// <https://w3c.github.io/web-locks/#dom-lock-mode>
    fn Mode(&self) -> LockMode {
        self.mode
    }
}
