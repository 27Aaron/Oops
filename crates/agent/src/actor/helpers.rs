use oops_proto::{Config, Event, JournalPayload, ReasoningEffort, TurnId};

use super::{SessionActor, TurnStepOutcome};
use crate::journal::strip_provider_specific_signatures;

impl SessionActor {
    pub(super) async fn apply_config_switch(&mut self, next_cfg: Config) -> TurnStepOutcome {
        let next_provider_client = match self.provider_factory {
            Some(factory) => match factory(&next_cfg) {
                Ok(built) => Some(built),
                Err(err) => return self.reject_command(err.to_string()).await,
            },
            None => None,
        };
        let previous_provider = self.config.config.provider;
        let next_provider = next_cfg.provider;
        let next_model = next_cfg.model.clone();
        if let Err(err) = self
            .journal
            .append(JournalPayload::ConfigChanged {
                provider: next_provider,
                model: next_model.clone(),
            })
            .await
        {
            return self.reject_command(err.to_string()).await;
        }
        if let Some(built) = next_provider_client {
            self.provider = built;
        }
        if next_provider != previous_provider {
            strip_provider_specific_signatures(&mut self.active_turns);
        }
        let next_effort = next_cfg.reasoning_effort;
        self.config.config = next_cfg;
        if self
            .emit(Event::ConfigUpdated {
                provider: next_provider,
                model: next_model,
                reasoning_effort: next_effort,
            })
            .await
        {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) async fn apply_reasoning_effort_switch(
        &mut self,
        effort: Option<ReasoningEffort>,
    ) -> TurnStepOutcome {
        if let Err(err) = self
            .journal
            .append(JournalPayload::ReasoningEffortChanged { effort })
            .await
        {
            return self.reject_command(err.to_string()).await;
        }
        self.config.config.switch_reasoning_effort(effort);
        if self
            .emit(Event::ConfigUpdated {
                provider: self.config.config.provider,
                model: self.config.config.model.clone(),
                reasoning_effort: effort,
            })
            .await
        {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) async fn reject_command(&self, reason: String) -> TurnStepOutcome {
        if self.emit(Event::CommandRejected { reason }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) fn restore_pre_turn_context_tokens(&mut self) {
        if let Some(baseline) = self.turn_baseline_context_tokens.take() {
            self.latest_context_tokens = baseline;
        }
    }

    pub(super) async fn fail_turn(&mut self, turn_id: TurnId, reason: String) -> bool {
        self.restore_pre_turn_context_tokens();
        let emit_reason = match self
            .journal
            .append(JournalPayload::TurnFailed {
                turn_id: turn_id.clone(),
                reason: reason.clone(),
            })
            .await
        {
            Ok(_) => reason,
            Err(err) => format!("{reason} (failed to persist turn failure: {err})"),
        };
        self.emit(Event::TurnFailed {
            turn_id,
            reason: emit_reason,
        })
        .await
    }

    pub(super) async fn emit_turn_failed_only(
        &mut self,
        turn_id: TurnId,
        reason: String,
    ) -> TurnStepOutcome {
        self.restore_pre_turn_context_tokens();
        if self.emit(Event::TurnFailed { turn_id, reason }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) async fn emit(&self, event: Event) -> bool {
        tokio::select! {
            () = self.cancel.cancelled() => false,
            res = self.event_tx.send(event) => res.is_ok(),
        }
    }
}
