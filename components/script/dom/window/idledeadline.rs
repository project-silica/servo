/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */


use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::RequestIdleCallbackBinding::IdleDeadlineMethods;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::cross_process_instant::CrossProcessInstant;

use crate::dom::bindings::codegen::Bindings::PerformanceBinding::DOMHighResTimeStamp;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
pub(crate) struct IdleDeadline {
    reflector_: Reflector,
    #[no_trace]
    deadline: CrossProcessInstant,
    did_timeout: bool,
}

impl IdleDeadline {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        deadline: CrossProcessInstant,
        did_timeout: bool,
    ) -> DomRoot<IdleDeadline> {
        reflect_dom_object(
            cx,
            Box::new(IdleDeadline {
                reflector_: Reflector::new(),
                deadline,
                did_timeout,
            }),
            global,
        )
    }
}

impl IdleDeadlineMethods<crate::DomTypeHolder> for IdleDeadline {
    fn TimeRemaining(&self) -> DOMHighResTimeStamp {
        let remaining = self.deadline - CrossProcessInstant::now();
        Finite::wrap((remaining.as_seconds_f64() * 1000.).max(0.))
    }

    fn DidTimeout(&self) -> bool {
        self.did_timeout
    }
}
