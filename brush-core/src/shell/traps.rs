//! Trap handling for the shell.

use crate::signals::{self, Disposition};
use crate::{
    ExecutionParameters, ExecutionResult, ProcessGroupPolicy, SourceInfo, error, traps::TrapSignal,
};

/// How deep a signal's trap runs inside itself at most (see `Shell::act_on_signals`).
const MAX_SIGNAL_TRAP_NESTING: usize = 8;

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Runs any exit steps for the shell.
    ///
    /// This currently includes invoking the `EXIT` trap handler, if any. If the handler
    /// exits the shell, its exit status becomes the shell's last exit status.
    pub async fn on_exit(&mut self) -> Result<(), error::Error> {
        self.run_exit_trap().await?;
        Ok(())
    }

    /// Invokes the `EXIT` trap handler, if any. If the handler exits the shell, returns
    /// the status it exits with, having made it the shell's last exit status.
    pub(crate) async fn run_exit_trap(&mut self) -> Result<Option<u8>, error::Error> {
        let params = self.default_exec_params();
        self.run_exit_trap_with(&params).await
    }

    /// [`Self::run_exit_trap`] with the given parameters: a subshell's, whose output may be
    /// redirected.
    pub(crate) async fn run_exit_trap_with(
        &mut self,
        params: &ExecutionParameters,
    ) -> Result<Option<u8>, error::Error> {
        if !self.traps.handles(TrapSignal::Exit) {
            return Ok(None);
        }

        let result = Box::pin(self.invoke_trap_handler(TrapSignal::Exit, params)).await?;

        if result.is_exit() {
            let status = result.exit_code.into();
            self.set_last_exit_status(status);
            Ok(Some(status))
        } else {
            Ok(None)
        }
    }

    /// Ends a subshell: runs its own `EXIT` trap, which may change its status.
    ///
    /// # Arguments
    ///
    /// * `result` - What the subshell's commands came to.
    /// * `params` - The subshell's execution parameters.
    pub(crate) async fn finish_subshell(
        &mut self,
        mut result: Result<ExecutionResult, error::Error>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if let Ok(Some(status)) = self.run_exit_trap_with(params).await
            && let Ok(result) = &mut result
        {
            result.exit_code = status.into();
        }
        result
    }

    /// Sets the trap for `signal`: `command` runs when it arrives; an empty one ignores it.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal (or pseudo-signal, such as `EXIT`) to trap.
    /// * `command` - The command to run.
    /// * `source_info` - Where the trap was set.
    pub fn set_trap(&mut self, signal: TrapSignal, command: String, source_info: SourceInfo) {
        match signal {
            TrapSignal::Signal(signal) => {
                let disposition = if command.is_empty() {
                    Disposition::Ignored
                } else {
                    Disposition::Trapped
                };
                if !self.signals.set_disposition(signal, disposition) {
                    return;
                }
            }
            TrapSignal::Exit => self.signals.follow_exit_trap(),
            TrapSignal::Debug | TrapSignal::Err | TrapSignal::Return => {}
        }
        self.traps.register_handler(signal, command, source_info);
    }

    /// Resets the trap for `signal` to its default.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal (or pseudo-signal) whose trap to remove.
    pub fn remove_trap(&mut self, signal: TrapSignal) {
        if let TrapSignal::Signal(signal) = signal
            && !self.signals.set_disposition(signal, Disposition::Default)
        {
            return;
        }
        self.traps.remove_handlers(signal);
    }

    /// Reports completion to this shell, not to the process that hosts all the shells.
    pub(crate) fn child_completed(&self) {
        if let Some(signal) = crate::sys::signal::CHILD_SIGNAL {
            self.signals.child_completed(
                self.call_stack
                    .is_trap_signal_active(TrapSignal::Signal(signal)),
            );
        }
    }

    /// Acts on the signals sent to the shell since it last looked: runs the trap of each
    /// trapped one, lowest number first. Returns the result to leave the shell with, if a
    /// signal ends it (status 128+n) or a trap exits it.
    ///
    /// # Arguments
    ///
    /// * `params` - Execution parameters for the traps.
    pub async fn act_on_signals(
        &mut self,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        if !self.signals.has_news() {
            return Ok(None);
        }
        loop {
            if let Some(signal) = self.signals.take_fatal() {
                return Ok(Some(signals::killed_by(signal)));
            }
            // A signal's trap runs inside itself when the signal arrives again, as bash's
            // does, but [`MAX_SIGNAL_TRAP_NESTING`] deep at most: one arriving deeper stays
            // pending until a handler at that depth ends, and then runs at that depth.
            let call_stack = &self.call_stack;
            let Some(signal) = self.signals.take_pending(|signal| {
                call_stack.trap_signal_depth(TrapSignal::Signal(signal)) < MAX_SIGNAL_TRAP_NESTING
            }) else {
                return Ok(None);
            };
            let count = if Some(signal) == crate::sys::signal::CHILD_SIGNAL {
                self.signals.take_children()
            } else {
                1
            };
            for _ in 0..count {
                let result =
                    Box::pin(self.invoke_trap_handler(TrapSignal::Signal(signal), params)).await?;
                if result.is_exit() {
                    return Ok(Some(result));
                }
            }
        }
    }

    /// Invokes the handler registered for `signal`, if any.
    ///
    /// Behavior varies by signal type:
    ///
    /// * **Per-signal recursion guard** — each trap guards against its own self-recursion, but
    ///   different traps *can* fire from within each other's handlers (matching bash semantics).
    ///
    /// * **Inheritance** — in functions and subshells, some traps are only inherited when the
    ///   corresponding shell option is enabled (e.g. `errtrace` / `set -E` for `ERR`, `functrace` /
    ///   `set -T` for `DEBUG`/`RETURN`).
    ///
    /// * **`$?` preservation** — `last_exit_status` is saved before and restored after the handler
    ///   runs so the trap does not clobber the status that triggered it.
    ///
    /// # Arguments
    ///
    /// * `signal`: Signal to run handler for.
    ///
    /// * `params`: Execution parameters to use for handler.
    pub(crate) async fn invoke_trap_handler(
        &mut self,
        signal: TrapSignal,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // Per-signal self-recursion guard: don't re-enter a trap that is
        // already being handled. Different traps *can* fire from each
        // other's handlers (e.g. ERR inside EXIT, EXIT inside ERR). A signal's trap may run
        // inside itself (see `act_on_signals`).
        if !matches!(signal, TrapSignal::Signal(_))
            && self.call_stack().is_trap_signal_active(signal)
        {
            return Ok(ExecutionResult::success());
        }

        // Don't fire traps that have been explicitly suppressed (e.g. DEBUG
        // during programmable completion).
        if self.call_stack().is_trap_delivery_suppressed() {
            return Ok(ExecutionResult::success());
        }

        // In functions and subshells, some traps are only inherited when the
        // corresponding option is enabled.
        if (self.in_function() || self.is_subshell())
            && !self.is_trap_inherited_in_current_scope(signal)
        {
            return Ok(ExecutionResult::success());
        }

        let Some(handler) = self.traps.get_handler(signal).cloned() else {
            return Ok(ExecutionResult::success());
        };

        // A subshell's parent's `EXIT` and signal traps are not the subshell's own.
        if handler.inherited && matches!(signal, TrapSignal::Exit | TrapSignal::Signal(_)) {
            return Ok(ExecutionResult::success());
        }

        let mut params = params.clone();
        params.process_group_policy = ProcessGroupPolicy::SameProcessGroup;

        // Each delivery sees the original pipeline, not the previous handler.
        let saved = self.save_command_status();
        let result = self
            .enter_trap_handler(signal, Some(&handler))
            .run_string(&handler.command, &handler.source_info, &params)
            .await;
        self.restore_command_status(saved);
        result
    }

    /// Returns whether the given trap signal is inherited in the current
    /// function or subshell scope.
    fn is_trap_inherited_in_current_scope(&self, signal: TrapSignal) -> bool {
        match signal {
            TrapSignal::Err => self.options().shell_functions_inherit_err_trap,
            TrapSignal::Debug | TrapSignal::Return => {
                self.options()
                    .shell_functions_inherit_debug_and_return_traps
            }
            // EXIT and system signals are always inherited — i.e. their visibility is
            // not gated by errtrace/functrace options. (The actual trap *state* for
            // subshells is managed separately via `Shell::clone`.)
            TrapSignal::Exit | TrapSignal::Signal(_) => true,
        }
    }
}
