//! Lazy external coroutines. Creation never suspends the VM or allocates a
//! call id. The first await transfers the original arguments to the host.

use std::sync::Arc;

use monty_types::SourceRange;

use super::{AwaitResult, CallFrame, CallResult, FrameExit, VM};
use crate::{
    args::{ArgValues, Signature},
    asyncio::{Coroutine, CoroutineState},
    bytecode::{CodeBuilder, Opcode, compiler::check_function_count_u16},
    exception_private::RunResult,
    expressions::Identifier,
    frozen::FrozenFunction,
    function::Function,
    heap::{DropGuard, HeapId, HeapObjectRead},
    intern::{CompileInterns, FunctionId},
    parse::CodeRange,
    value::Value,
};

impl<'h> VM<'h> {
    /// Save the call without crossing the host boundary.
    pub(crate) fn capture_host_call(&mut self, name: Arc<str>, args: ArgValues) -> RunResult<CallResult> {
        let mut guard = DropGuard::new(args, self);
        let id = FrozenFunction::HostAwait.resolve(guard.ctx().interns)?;
        let (args, vm) = guard.into_parts();
        vm.ext_function_load_ip = None;
        let coro = Coroutine::host_call(id, name, args, vm.suspension_range());
        Ok(CallResult::Value(Value::allocate(coro, vm.heap)))
    }

    /// Reuse the user's Await instruction to consume the host's future.
    /// A direct result becomes a settled future at the same instruction.
    pub(super) fn await_host_coroutine(
        &mut self,
        coro: &HeapObjectRead<'h, Coroutine>,
        at_await_opcode: bool,
    ) -> RunResult<AwaitResult> {
        if !at_await_opcode {
            // asyncio.run has no Await instruction to resume at.
            self.call_frozen_exact(FrozenFunction::HostAwait, [])?;
            self.heap.inc_ref(coro.id());
            self.push(Value::Ref(coro.id()));
            return Ok(AwaitResult::FramePushed);
        }
        let value = coro.get_mut(self.heap);
        value.state = CoroutineState::Running;
        let args = value.take_host_args();
        let host = value.host.as_ref().expect("host coroutine");
        let function_name = host.name.to_string();
        let range = host.position;
        let position = range.map_or_else(SourceRange::unknown, |range| self.source_position(range));
        self.current_frame.ip -= 1;
        Ok(AwaitResult::Dispatch(Box::new(FrameExit::ExternalCall {
            function_name,
            args,
            is_async: true,
            deferred_from: Some(position),
            name_load_ip: None,
            call_id: self.allocate_call_id(),
        })))
    }

    /// Tasks start with an empty stack and no caller. Install just the
    /// two-instruction continuation that a normal awaited call already has.
    pub(super) fn start_host_task(&mut self, id: HeapId, function_id: FunctionId) -> RunResult<()> {
        self.enter_frozen_frame()?;
        self.current_frame = CallFrame::new_function(
            &self.interns.get_function(function_id).code,
            self.stack.len(),
            0,
            self.exception_stack.len(),
            function_id,
            None,
            None,
        );
        self.suspended_frames.clear();
        self.heap.inc_ref(id);
        self.push(Value::Ref(id));
        Ok(())
    }
}

/// A task root awaits its single stack value and returns the result.
/// No Python compilation, wrapper arguments or extra opcodes are required.
pub(crate) fn compile_host_await(interns: &mut CompileInterns<'_>) -> RunResult<FunctionId> {
    let index = check_function_count_u16(interns.functions_len(), CodeRange::default())
        .map_err(|err| err.into_run_error(""))?;
    let mut code = CodeBuilder::new();
    code.new_code_region(1);
    code.emit(Opcode::Await).expect("fixed await instruction fits");
    code.emit(Opcode::ReturnValue).expect("fixed return instruction fits");
    let name = Identifier::new(interns.intern("__monty_host_await"), CodeRange::default());
    interns.push_function(Function::new(
        name,
        Signature::default(),
        0,
        vec![],
        vec![],
        vec![],
        vec![],
        0,
        false,
        code.build(),
    ));
    Ok(FunctionId::from_index(index))
}
