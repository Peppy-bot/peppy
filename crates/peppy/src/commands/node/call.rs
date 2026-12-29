//! `peppy node call <instance> <member>`: calls one service or action of a
//! running instance as a client with no node, and writes how the call ends
//! as JSON lines on standard output.
//!
//! The command reads the pinned documents of the instance from the daemon,
//! builds the request or the goal from `--args`, `--set` and `--file` (see
//! [`super::request`]), and sends it itself with the codec and the clients
//! of the MCP server, as the sender of its process: a provider cancels the
//! goals of a sender that is gone.
//!
//! The output is a `{"feedback": ...}` line for each feedback message of a
//! goal, then one line that says how the call ended, with an `outcome`:
//! `completed` with the `response` of a service or the `result` of a goal,
//! `refused` or `failed` with the `failure_kind` and the `message` of the
//! provider, `cancelled` with the `reason` and the `result`, `abandoned` or
//! `expired` with a `message`. An error reply of a service is a refusal by
//! its provider. A failure kind that the contract of the member does not
//! list is a warning, and the end stands. The command exits with the code
//! of the end (see [`CallEnd`]).
//!
//! A Ctrl-C during a goal sends the provider a cancel, and the command
//! follows the goal to its end. A second Ctrl-C ends the command at once
//! with code 130: its process ends, so the provider cancels the goal of a
//! sender that is gone. A Ctrl-C while a service call waits for its response
//! ends the command at once with code 130.
//!
//! A member with the mark `moves_robot` keeps the fleet rules of the stack,
//! as an MCP server does ([`MoveRules`]): the command asks the daemon of the
//! fleet whether it may call the member, and refuses the call with the
//! failure kind and the message of a refusal, with the code of a refusal.
//! While its goal on such a member runs, the command follows the changes of
//! the fleet, and at a halt it cancels the goal as at a Ctrl-C.

use super::interfaces::{Member, MemberAddress, SelectedMember};
use super::json_lines::write_json_line;
use super::request::MessageArguments;
use crate::commands::action_poll::{CtrlC, Interrupts};
use crate::commands::robot_leases::fleet_daemon;
use crate::context::AppContext;
use crate::error::{CallEnd, Error, Result};
use config::node::InterfaceKind;
use config::runtime::LinkTarget;
use mcp_server::{MarkedGoal, MoveClearance, MoveRefused, MoveRules};
use peppy_codec::ConversionError;
use peppy_codec::consumer::{
    ActionClient, ConsumerError, ConsumerIdentity, GoalHandle, GoalOutcome, MemberBinding,
    ServiceClient,
};
use peppylib::PeppyError;
use peppylib::messaging::{
    CancelState, DEFAULT_FEEDBACK_BOUND, Failure, MessengerHandle, ProducerRef,
};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::warn;

/// How long a provider has to admit a goal.
const ADMISSION_TIMEOUT: Duration = crate::commands::GOAL_TIMEOUT;

/// How long a provider has to answer the cancel of a goal.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one request for the end of a goal waits before the command
/// asks again. The provider answers the request at the end of the goal, so
/// the command follows a goal of any length.
const RESULT_WAIT: Duration = Duration::from_mins(1);

/// What `peppy node call` calls.
#[derive(Debug)]
pub struct CallParams {
    /// The instance, one of its slots, and one endpoint of a slot that offers
    /// several.
    pub target: LinkTarget,
    pub member: String,
    /// The kind of the member, which tells apart a service and an action of
    /// one name; `None` looks among both.
    pub kind: Option<CallKind>,
    pub message: MessageArguments,
}

/// The kinds of member that `peppy node call` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CallKind {
    Service,
    Action,
}

/// The kinds of member that a call of the kind `kind` looks among.
fn kinds_to_call(kind: Option<CallKind>) -> &'static [InterfaceKind] {
    match kind {
        Some(CallKind::Service) => &[InterfaceKind::Service],
        Some(CallKind::Action) => &[InterfaceKind::Action],
        None => &[InterfaceKind::Service, InterfaceKind::Action],
    }
}

pub(super) fn call(ctx: &Arc<AppContext>, params: CallParams) -> Result<()> {
    crate::commands::block_on(call_writing(ctx, params, &mut std::io::stdout()))
}

/// `peppy node call`, writing its lines to `out`.
pub async fn call_writing(
    ctx: &Arc<AppContext>,
    params: CallParams,
    out: &mut impl Write,
) -> Result<()> {
    let conn = ctx.connect_to_daemon().await?;
    let interfaces = super::interfaces::fetch(&conn, params.target.instance_id.as_str()).await?;
    let selected = interfaces
        .select(
            params.target.endpoint.as_ref(),
            &params.member,
            kinds_to_call(params.kind),
        )
        .map_err(Error::ExecutionFailed)?;
    let call = MemberCall::new(&selected, &params.message)?;
    let caller = crate::commands::command_line_caller(&conn);
    let rules = if call.moves_robot {
        let rules = MoveRules::new(
            conn.messenger.clone(),
            caller.clone(),
            fleet_daemon(&conn).await?,
        )
        .map_err(|error| Error::ExecutionFailed(error.to_string()))?;
        Some(rules)
    } else {
        None
    };
    call.run(
        conn.messenger,
        &caller,
        rules.as_ref(),
        &mut CtrlC::listen(),
        out,
    )
    .await
}

/// One call of a service or an action of an instance, ready to send: the
/// client of the member, where it is served, and the message.
pub(crate) struct MemberCall {
    /// The full name of the member, which the messages of the command name.
    name: String,
    binding: MemberBinding,
    producer: ProducerRef,
    message: Value,
    client: CallClient,
    /// Whether the member has the mark `moves_robot`.
    moves_robot: bool,
}

enum CallClient {
    Service(ServiceClient),
    Action(ActionClient),
}

impl MemberCall {
    /// The call of `selected` with the message `arguments` give, its codecs
    /// laid out from the formats of the pinned manifest.
    pub(super) fn new(selected: &SelectedMember<'_>, arguments: &MessageArguments) -> Result<Self> {
        let name = selected.full_name.clone();
        let MemberAddress::Interface { target } = &selected.address else {
            return Err(topic_is_not_called(&name));
        };
        let label = selected.codec_label();
        let (client, message_format) = match selected.member {
            Member::Service(service) => {
                let client = ServiceClient::of_service(
                    &label,
                    &service.service,
                    service.failure_kinds.clone(),
                )
                .map_err(|error| selected.codec_error(&error))?;
                let request = service.service.request_message_format.as_ref();
                (CallClient::Service(client), request)
            }
            Member::Action(action) => {
                let client =
                    ActionClient::of_action(&label, &action.action, action.failure_kinds.clone())
                        .map_err(|error| selected.codec_error(&error))?;
                let goal = action
                    .action
                    .goal_service
                    .as_ref()
                    .and_then(|goal| goal.request_message_format.as_ref());
                (CallClient::Action(client), goal)
            }
            Member::Topic(_) => return Err(topic_is_not_called(&name)),
        };
        let message = arguments
            .build(message_format)
            .map_err(|reason| Error::ExecutionFailed(format!("`{name}`: {reason}")))?;
        Ok(Self {
            binding: MemberBinding {
                target: target.clone(),
                member: selected.member.name().to_owned(),
            },
            producer: selected.producer.clone(),
            moves_robot: selected.member.moves_robot(),
            name,
            message,
            client,
        })
    }

    /// Sends the call as `caller` and follows it to its end, writing its
    /// lines to `out`; `interrupts` gives the Ctrl-C presses. `rules` are the
    /// fleet rules that a call of a member that moves a robot keeps.
    pub(super) async fn run(
        &self,
        messenger: &MessengerHandle,
        caller: &ConsumerIdentity,
        rules: Option<&MoveRules>,
        interrupts: &mut impl Interrupts,
        out: &mut impl Write,
    ) -> Result<()> {
        let clearance = match rules {
            Some(rules) => Some((rules, self.check_move(rules, out).await?)),
            None => None,
        };
        match &self.client {
            CallClient::Service(client) => {
                self.call_service(client, messenger, caller, interrupts, out)
                    .await
            }
            CallClient::Action(client) => {
                let mut goal = self.send_goal(client, messenger, caller, out).await?;
                let marked =
                    clearance.map(|(rules, clearance)| rules.follow_marked_goal(clearance));
                let outcome = self
                    .follow(
                        &mut goal,
                        client.reports_feedback(),
                        messenger,
                        marked.as_ref(),
                        interrupts,
                        out,
                    )
                    .await?;
                self.report_outcome(outcome, out)
            }
        }
    }

    /// Asks the daemon of the fleet whether the command may call the member
    /// on its instance: a refusal ends the call with the kind and the message
    /// of the daemon.
    async fn check_move(&self, rules: &MoveRules, out: &mut impl Write) -> Result<MoveClearance> {
        match rules.check(&self.producer).await {
            Ok(clearance) => Ok(clearance),
            Err(MoveRefused::Refused(refusal)) => Err(self.refusal(
                &Failure::new(refusal.kind().clone(), refusal.message()),
                out,
            )?),
            Err(MoveRefused::Unanswered(message)) => Err(Error::ExecutionFailed(format!(
                "`{}` moves a robot, and {message}",
                self.name
            ))),
        }
    }

    /// Calls the service and waits for its response, or for a Ctrl-C.
    async fn call_service(
        &self,
        client: &ServiceClient,
        messenger: &MessengerHandle,
        caller: &ConsumerIdentity,
        interrupts: &mut impl Interrupts,
        out: &mut impl Write,
    ) -> Result<()> {
        let response = tokio::select! {
            biased;
            () = interrupts.next() => {
                return Err(Error::Interrupted(format!(
                    "Stopped waiting for the response of `{}`",
                    self.name
                )));
            }
            response = client.call(
                messenger,
                caller,
                &self.binding,
                &self.producer,
                &self.message,
                None,
            ) => response,
        };
        let error = match response {
            Ok(response) => {
                write_json_line(
                    out,
                    &json!({ "outcome": "completed", "response": response }),
                )?;
                return Ok(());
            }
            Err(error) => error,
        };
        let failure = error_reply(&error).or_else(|| self.undeclared_failure(&error));
        if let Some(failure) = failure {
            return Err(self.refusal(failure, out)?);
        }
        Err(Error::ExecutionFailed(format!(
            "The call of `{}` failed: {error}",
            self.name
        )))
    }

    /// Sends the goal and reads its admission: a refused goal ends the call.
    async fn send_goal(
        &self,
        client: &ActionClient,
        messenger: &MessengerHandle,
        caller: &ConsumerIdentity,
        out: &mut impl Write,
    ) -> Result<GoalHandle> {
        let sent = client
            .fire_goal(
                messenger,
                caller,
                &self.binding,
                &self.producer,
                &self.message,
                DEFAULT_FEEDBACK_BOUND,
                ADMISSION_TIMEOUT,
            )
            .await;
        let goal = match sent {
            Ok(goal) => goal,
            Err(error) => {
                if let Some(refusal) = self.undeclared_failure(&error) {
                    return Err(self.refusal(refusal, out)?);
                }
                return Err(Error::ExecutionFailed(format!(
                    "The goal of `{}` was not sent: {error}",
                    self.name
                )));
            }
        };
        if let Some(refusal) = goal.refusal() {
            return Err(self.refusal(refusal, out)?);
        }
        Ok(goal)
    }

    /// Follows the goal to its end: writes each feedback message, sends the
    /// provider a cancel at the first Ctrl-C or when the fleet rules stop the
    /// goal (`marked`: a halt, or the end of the follow of the changes), and
    /// stops at the second Ctrl-C.
    async fn follow(
        &self,
        goal: &mut GoalHandle,
        reports_feedback: bool,
        messenger: &MessengerHandle,
        marked: Option<&MarkedGoal>,
        interrupts: &mut impl Interrupts,
        out: &mut impl Write,
    ) -> Result<std::result::Result<GoalOutcome, ConsumerError>> {
        let mut feedback_open = reports_feedback;
        let mut cancel: Option<JoinHandle<std::result::Result<CancelState, ConsumerError>>> = None;
        let mut cancel_sent = false;
        let fleet_stop = async {
            match marked {
                Some(marked) => marked.must_stop().await,
                None => std::future::pending().await,
            }
        };
        let mut fleet_stop = std::pin::pin!(fleet_stop);
        loop {
            let step = tokio::select! {
                biased;
                stop = &mut fleet_stop, if !cancel_sent => {
                    cancel_sent = true;
                    warn!("Cancelling the goal of `{}`: {stop}", self.name);
                    cancel = Some(tokio::spawn(goal.cancel_request(messenger, CANCEL_TIMEOUT)));
                    continue;
                }
                () = interrupts.next() => {
                    if cancel_sent {
                        return Err(Error::Interrupted(format!(
                            "Stopped waiting for the end of the goal of `{}`; its provider \
                             cancels the goal as this command ends",
                            self.name
                        )));
                    }
                    cancel_sent = true;
                    warn!(
                        "Cancelling the goal of `{}`; press Ctrl-C again to stop at once",
                        self.name
                    );
                    cancel = Some(tokio::spawn(goal.cancel_request(messenger, CANCEL_TIMEOUT)));
                    continue;
                }
                reply = async { cancel.as_mut().expect("a cancel is on its way").await },
                    if cancel.is_some() =>
                {
                    cancel = None;
                    if self.after_cancel(reply) == AfterCancel::ReadTheEnd {
                        feedback_open = false;
                    }
                    continue;
                }
                step = next_step(goal, &mut feedback_open, messenger) => step,
            };
            match step {
                Step::Feedback(feedback) => {
                    write_json_line(out, &json!({ "feedback": feedback }))?;
                }
                Step::Unconvertible(error) => warn!(
                    "A feedback message of `{}` does not convert, and is not shown: {error}",
                    self.name
                ),
                Step::FeedbackEnded => {}
                Step::FellBehind { bound } => {
                    return Err(Error::ExecutionFailed(format!(
                        "The command fell behind the feedback of `{}` by more than {bound} unread \
                         messages, so it cancelled the goal",
                        self.name
                    )));
                }
                Step::Ended(outcome) => return Ok(outcome),
            }
        }
    }

    /// Reads the provider's reply to the cancel: a goal that had already
    /// ended has its end read at once. A provider that does not know the
    /// goal, or a cancel that did not reach it, is a warning, and the command
    /// goes on following the goal.
    fn after_cancel(
        &self,
        reply: std::result::Result<
            std::result::Result<CancelState, ConsumerError>,
            tokio::task::JoinError,
        >,
    ) -> AfterCancel {
        match reply {
            Ok(Ok(CancelState::Signalled)) => AfterCancel::KeepFollowing,
            Ok(Ok(CancelState::AlreadyTerminal)) => AfterCancel::ReadTheEnd,
            Ok(Ok(CancelState::Unknown)) => {
                warn!(
                    "The provider of `{}` does not know the goal it was asked to cancel",
                    self.name
                );
                AfterCancel::KeepFollowing
            }
            Ok(Err(error)) => {
                warn!(
                    "The cancel of the goal of `{}` did not reach its provider: {error}",
                    self.name
                );
                AfterCancel::KeepFollowing
            }
            Err(error) => {
                warn!(
                    "The cancel of the goal of `{}` did not run: {error}",
                    self.name
                );
                AfterCancel::KeepFollowing
            }
        }
    }

    /// Writes how the goal ended, and gives the end of the command.
    fn report_outcome(
        &self,
        outcome: std::result::Result<GoalOutcome, ConsumerError>,
        out: &mut impl Write,
    ) -> Result<()> {
        let name = &self.name;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                let Some(failure) = self.undeclared_failure(&error) else {
                    return Err(Error::ExecutionFailed(format!(
                        "Cannot read how the goal of `{name}` ended: {error}"
                    )));
                };
                GoalOutcome::Failed(failure.clone())
            }
        };
        match outcome {
            GoalOutcome::Completed(result) => {
                write_json_line(out, &json!({ "outcome": "completed", "result": result }))?;
                Ok(())
            }
            GoalOutcome::Cancelled { reason, result } => {
                write_json_line(
                    out,
                    &json!({ "outcome": "cancelled", "reason": reason, "result": result }),
                )?;
                Err(Error::ended(
                    CallEnd::Cancelled,
                    format!("The goal of `{name}` was {reason}"),
                ))
            }
            GoalOutcome::Failed(failure) => {
                write_failure_line(out, "failed", &failure)?;
                Err(Error::ended(
                    CallEnd::Failed,
                    format!(
                        "The goal of `{name}` failed ({}): {}",
                        failure.kind(),
                        failure.message()
                    ),
                ))
            }
            GoalOutcome::Abandoned => {
                let message = "the provider abandoned the goal";
                write_json_line(out, &json!({ "outcome": "abandoned", "message": message }))?;
                Err(Error::ended(
                    CallEnd::Abandoned,
                    format!("The goal of `{name}` ended without a result: {message}"),
                ))
            }
            GoalOutcome::Expired => {
                let message = "the goal ended, and its result is no longer readable";
                write_json_line(out, &json!({ "outcome": "expired", "message": message }))?;
                Err(Error::ended(
                    CallEnd::Expired,
                    format!("The goal of `{name}` expired: {message}"),
                ))
            }
        }
    }

    /// The error reply, refusal or failure that `error` carries when its
    /// kind is one that the member does not list. The provider broke its
    /// contract: the command warns of it, and reports the end that the
    /// provider gave all the same.
    fn undeclared_failure<'e>(&self, error: &'e ConsumerError) -> Option<&'e Failure> {
        let ConsumerError::UndeclaredFailureKind { failure, .. } = error else {
            return None;
        };
        warn!("`{}`: {error}", self.name);
        Some(failure)
    }

    /// Writes the refusal of the provider, and gives the end of the command.
    fn refusal(&self, failure: &Failure, out: &mut impl Write) -> Result<Error> {
        write_failure_line(out, "refused", failure)?;
        Ok(Error::ended(
            CallEnd::Refused,
            format!(
                "`{}` refused ({}): {}",
                self.name,
                failure.kind(),
                failure.message()
            ),
        ))
    }
}

/// What the provider's reply to a cancel leaves the command to do.
#[derive(Debug, PartialEq, Eq)]
enum AfterCancel {
    KeepFollowing,
    ReadTheEnd,
}

/// One step of a followed goal.
enum Step {
    Feedback(Value),
    /// A feedback message that does not convert: the provider sent it for
    /// the goal all the same, and the goal goes on.
    Unconvertible(ConversionError),
    /// The provider closed the feedback stream at the end of the goal, or
    /// is gone.
    FeedbackEnded,
    /// The command fell behind the feedback by more than `bound` unread
    /// messages, and the handle of the goal cancelled it.
    FellBehind {
        bound: usize,
    },
    /// The end of the goal, or why it cannot be read.
    Ended(std::result::Result<GoalOutcome, ConsumerError>),
}

/// The next step of `goal`: its next feedback message while the stream is
/// open, then its end. The provider answers a request for the end at the end
/// of the goal, so a request that times out is sent again. Cancel safe: a
/// dropped call leaves `feedback_open` as it was, and the next call asks
/// again.
async fn next_step(
    goal: &mut GoalHandle,
    feedback_open: &mut bool,
    messenger: &MessengerHandle,
) -> Step {
    if *feedback_open {
        return match goal.next_feedback().await {
            Ok(Some(feedback)) => Step::Feedback(feedback),
            Err(ConsumerError::Conversion(error)) => Step::Unconvertible(error),
            Err(ConsumerError::Messaging(PeppyError::ActionFeedbackOverflow { bound, .. })) => {
                Step::FellBehind { bound }
            }
            Ok(None) | Err(_) => {
                *feedback_open = false;
                Step::FeedbackEnded
            }
        };
    }
    loop {
        match goal.result(messenger, RESULT_WAIT).await {
            Err(ConsumerError::Messaging(PeppyError::ActionResultTimeout { .. })) => {}
            outcome => return Step::Ended(outcome),
        }
    }
}

/// The error reply of a service that `error` carries, with a kind that the
/// member lists.
fn error_reply(error: &ConsumerError) -> Option<&Failure> {
    let ConsumerError::Messaging(messaging) = error else {
        return None;
    };
    messaging.failure()
}

/// The line of a refused or a failed call: the `outcome`, and the
/// `failure_kind` and the `message` of the provider, as the MCP server gives
/// them.
fn write_failure_line(out: &mut impl Write, outcome: &str, failure: &Failure) -> Result<()> {
    write_json_line(
        out,
        &json!({
            "outcome": outcome,
            "failure_kind": failure.kind().as_str(),
            "message": failure.message(),
        }),
    )?;
    Ok(())
}

fn topic_is_not_called(name: &str) -> Error {
    Error::ExecutionFailed(format!(
        "`{name}` is a topic: `peppy node echo` prints its messages"
    ))
}

/// The ends of a call, each with its line and its exit code, against
/// providers of the instance of [`super::test_fixtures`] on the in-process
/// mock messaging. The presses come from the test, at fixed points.
#[cfg(test)]
mod tests {
    use super::super::interfaces::InstanceInterfaces;
    use super::super::test_fixtures::{
        CORE_NODE, INSTANCE, caller, codec, documents, documents_offering, endpoint,
        mock_messenger, payload,
    };
    use super::*;
    use crate::commands::action_poll::test_support::{
        Presses, next_goal, presses, presses_on_demand,
    };
    use config::failure_kind::FailureKindName;
    use core_node_api::encoding::InstanceDocuments;
    use daemon_config::daemon_interface::DaemonInterface;
    use daemon_config::daemon_interface::robot_leases::{ChangeKind, FleetChange, FleetListing};
    use peppylib::Payload;
    use peppylib::messaging::{
        CancelCause, ConcurrentAction, GoalContext, NonEmptyPayload, SenderTarget, ServedTarget,
        ServiceAnswer, ServiceMessenger,
    };
    use serde_json::json;

    const FEEDBACK: &str = r#"{ progress: "f64" }"#;
    const RESULT: &str = r#"{ reached: "bool" }"#;

    fn unreachable() -> Failure {
        Failure::new(
            FailureKindName::parse("unreachable").expect("a kind name"),
            "no plan to the target",
        )
    }

    /// A failure with a kind that the contract of `limb_motion` does not
    /// list.
    fn overheated() -> Failure {
        Failure::new(
            FailureKindName::parse("overheated").expect("a kind name"),
            "the motors are too hot",
        )
    }

    /// The line of an end with the kind `overheated`.
    fn overheated_line(outcome: &str) -> Value {
        json!({
            "outcome": outcome,
            "failure_kind": "overheated",
            "message": "the motors are too hot",
        })
    }

    /// The call of `member` with the fields `settings` give.
    fn member_call(member: &str, settings: &[&str]) -> MemberCall {
        call_of(&documents(), None, member, settings)
    }

    /// The call of `member`, at the endpoint `at` when it names one, on the
    /// instance that `documents` describe.
    fn call_of(
        documents: &InstanceDocuments,
        at: Option<&str>,
        member: &str,
        settings: &[&str],
    ) -> MemberCall {
        let interfaces = InstanceInterfaces::from_documents(documents).expect("the interfaces");
        let selected = interfaces
            .select(at.map(endpoint).as_ref(), member, kinds_to_call(None))
            .expect("the member");
        let arguments = MessageArguments {
            args: None,
            settings: settings
                .iter()
                .map(|s| s.parse().expect("a setting"))
                .collect(),
            files: Vec::new(),
        };
        MemberCall::new(&selected, &arguments).expect("the call builds")
    }

    /// The lines the command wrote.
    fn lines(out: &[u8]) -> Vec<Value> {
        std::str::from_utf8(out)
            .expect("UTF-8 output")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect()
    }

    /// What the instance serves of `limb_motion:v1` at the endpoint `at`.
    fn limb_motion(at: &str) -> ServedTarget {
        SenderTarget::contract("limb_motion", "v1")
            .expect("a target")
            .at(endpoint(at))
    }

    /// The instance's `check_move` service at the endpoint `at`, which answers
    /// each request with `answer`.
    async fn serve_check_move(
        messenger: &MessengerHandle,
        at: &str,
        answer: impl Fn(Value) -> ServiceAnswer + Send + Sync + 'static,
    ) {
        let mut served = ServiceMessenger::listen(
            messenger,
            CORE_NODE,
            INSTANCE,
            limb_motion(at),
            "check_move",
        )
        .await
        .expect("the service listens");
        let request = codec(r#"{ joints: { $type: "array", $items: "f64" } }"#);
        tokio::spawn(async move {
            let _ = served
                .handle_requests(|context| {
                    let decoded = request
                        .decode(context.message().payload_bytes().as_ref())
                        .expect("the request decodes");
                    let answered = answer(decoded);
                    async move { answered }
                })
                .await;
        });
    }

    /// The instance's `move_to` action, on its goal engine.
    async fn move_to_provider(messenger: &MessengerHandle) -> ConcurrentAction {
        ConcurrentAction::expose(
            messenger,
            CORE_NODE,
            INSTANCE,
            limb_motion("motion"),
            "move_to",
            true,
        )
        .await
        .expect("the action is exposed")
    }

    /// Accepts the next goal of `engine` after it checks its request.
    async fn accept_move_to(engine: &mut ConcurrentAction) -> GoalContext {
        let goal = next_goal(engine).await;
        let request = codec(r#"{ joints: { $type: "array", $items: "f64", $length: 3 } }"#)
            .decode(goal.request_bytes())
            .expect("the goal decodes");
        assert_eq!(request, json!({"joints": [0.1, 0.2, 0.3]}));
        goal.accept(Payload::new())
            .await
            .expect("the goal is accepted")
    }

    async fn run(
        call: &MemberCall,
        messenger: &MessengerHandle,
        presses: &mut Presses,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        call.run(messenger, &caller(), None, presses, out).await
    }

    /// The per-boot instance id of the daemon of the fleet.
    const FLEET_DAEMON: &str = "core-boot";

    fn robot_leases() -> ServedTarget {
        let interface = DaemonInterface::RobotLeases;
        SenderTarget::contract(interface.name(), interface.tag())
            .expect("a target")
            .at(interface.endpoint())
    }

    /// The codec of one side of a member of `robot_leases:v1`.
    fn robot_leases_codec(
        format: Option<&config::node::MessageFormat>,
    ) -> peppy_codec::MessageCodec {
        peppy_codec::MessageCodec::of_payload("test_robot_leases", format)
            .expect("the format lays out")
            .expect("the side has a format")
    }

    /// The fleet rules of the command, against the daemon of the fleet on
    /// the mock messaging.
    fn fleet_rules(messenger: &MessengerHandle) -> MoveRules {
        MoveRules::new(
            messenger.clone(),
            caller(),
            ProducerRef::new(CORE_NODE, FLEET_DAEMON).at(DaemonInterface::RobotLeases.endpoint()),
        )
        .expect("the codecs of robot_leases:v1 lay out")
    }

    /// The `check_move` of the daemon of the fleet, which answers each
    /// request with `answer`.
    async fn serve_fleet_check_move(messenger: &MessengerHandle, answer: Value) {
        let document = DaemonInterface::RobotLeases.document();
        let response = robot_leases_codec(
            document
                .service("check_move")
                .and_then(|service| service.response_message_format.as_ref()),
        );
        let mut endpoint = ServiceMessenger::listen(
            messenger,
            CORE_NODE,
            FLEET_DAEMON,
            robot_leases(),
            "check_move",
        )
        .await
        .expect("the service listens");
        let answer = Payload::from(response.encode(&answer).expect("the answer encodes"));
        tokio::spawn(async move {
            let _ = endpoint
                .handle_requests(|_context| {
                    let answer = answer.clone();
                    async move { Ok(answer) }
                })
                .await;
        });
    }

    /// One feedback of `changes`: a listing that gives a halt, at a later
    /// revision than the move check of the call.
    fn halted_listing() -> NonEmptyPayload {
        let document = DaemonInterface::RobotLeases.document();
        let feedback = robot_leases_codec(
            document
                .action("changes")
                .and_then(|action| action.feedback_topic.as_ref())
                .map(|feedback| &feedback.message_format),
        );
        let change = serde_json::to_value(FleetChange {
            change: ChangeKind::HaltStart,
            robot: String::new(),
            revision: 2,
            listing: FleetListing {
                halted: true,
                halted_by: "`peppy-cli` on `robot-7`".to_owned(),
                ..FleetListing::default()
            },
        })
        .expect("a change serializes");
        NonEmptyPayload::try_new(Payload::from(
            feedback.encode(&change).expect("the change encodes"),
        ))
        .expect("an encoded message is never empty")
    }

    /// A call of a member that moves a robot, which the daemon of the fleet
    /// refuses, sends nothing to the provider and ends refused with the kind
    /// and the message of the daemon, and exit code 3.
    #[tokio::test]
    async fn a_marked_call_that_the_fleet_refuses_ends_refused_with_exit_code_3() {
        let messenger = mock_messenger().await;
        serve_fleet_check_move(
            &messenger,
            json!({
                "refusal": {
                    "failure_kind": "leased",
                    "message": "`director_inst` leases `alpha` for the run `tidy`",
                },
                "revision": "1",
            }),
        )
        .await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();

        let error = call
            .run(
                &messenger,
                &caller(),
                Some(&fleet_rules(&messenger)),
                &mut presses(0),
                &mut out,
            )
            .await
            .expect_err("the daemon refuses the move");

        assert_eq!(error.exit_code(), CallEnd::Refused.exit_code());
        assert_eq!(
            lines(&out),
            [json!({
                "outcome": "refused",
                "failure_kind": "leased",
                "message": "`director_inst` leases `alpha` for the run `tidy`",
            })]
        );
    }

    /// While its goal on a member that moves a robot runs, the command
    /// follows the changes of the fleet, and at a halt it sends the provider
    /// a cancel and follows the goal to the end the provider gives it.
    #[tokio::test]
    async fn a_halt_cancels_the_goal_of_a_marked_member() {
        let messenger = mock_messenger().await;
        serve_fleet_check_move(&messenger, json!({ "revision": "1" })).await;
        let mut changes = ConcurrentAction::expose(
            &messenger,
            CORE_NODE,
            FLEET_DAEMON,
            robot_leases(),
            "changes",
            true,
        )
        .await
        .expect("the daemon serves changes");
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let rules = fleet_rules(&messenger);
        let caller = caller();
        let mut presses = presses(0);
        let mut out = Vec::new();

        let (ended, ()) = tokio::join!(
            call.run(&messenger, &caller, Some(&rules), &mut presses, &mut out),
            async {
                let context = accept_move_to(&mut engine).await;
                let follow = next_goal(&mut changes)
                    .await
                    .accept(Payload::new())
                    .await
                    .expect("the daemon admits the follow");
                follow
                    .publish_feedback(halted_listing())
                    .await
                    .expect("the daemon gives the halt");
                context.cancel_signal().await;
                context
                    .complete_cancelled(
                        "stopped at the halt",
                        payload(RESULT, &json!({"reached": false})),
                    )
                    .await
                    .expect("the goal ends cancelled");
            }
        );

        let error = ended.expect_err("the halt cancelled the goal");
        assert_eq!(error.exit_code(), CallEnd::Cancelled.exit_code());
        assert_eq!(
            lines(&out),
            [json!({
                "outcome": "cancelled",
                "reason": "stopped at the halt",
                "result": {"reached": false},
            })]
        );
    }

    const JOINTS: &str = "joints=[0.1, 0.2, 0.3]";

    #[tokio::test]
    async fn a_service_that_responds_gives_its_response_and_exit_code_0() {
        let messenger = mock_messenger().await;
        serve_check_move(&messenger, "motion", |request| {
            assert_eq!(request, json!({"joints": [0.1, 0.2, 0.3]}));
            Ok(payload(
                r#"{ reachable: "bool" }"#,
                &json!({"reachable": true}),
            ))
        })
        .await;
        let mut out = Vec::new();

        run(
            &member_call("check_move", &[JOINTS]),
            &messenger,
            &mut presses(0),
            &mut out,
        )
        .await
        .expect("the service responds");

        assert_eq!(
            lines(&out),
            [json!({"outcome": "completed", "response": {"reachable": true}})]
        );
    }

    /// One instance serves a contract at each of its named endpoints: the call
    /// reaches the one that the command names.
    #[tokio::test]
    async fn a_call_reaches_the_named_endpoint_only() {
        let messenger = mock_messenger().await;
        for (at, reachable) in [("motion/alpha.left", false), ("motion/alpha.right", true)] {
            serve_check_move(&messenger, at, move |_| {
                Ok(payload(
                    r#"{ reachable: "bool" }"#,
                    &json!({"reachable": reachable}),
                ))
            })
            .await;
        }
        let documents = documents_offering(&["motion/alpha.left", "motion/alpha.right"]);

        for (at, reachable) in [("motion/alpha.left", false), ("motion/alpha.right", true)] {
            let mut out = Vec::new();
            run(
                &call_of(&documents, Some(at), "check_move", &[JOINTS]),
                &messenger,
                &mut presses(0),
                &mut out,
            )
            .await
            .expect("the endpoint responds");
            assert_eq!(
                lines(&out),
                [json!({"outcome": "completed", "response": {"reachable": reachable}})],
                "{at}"
            );
        }
    }

    /// A service of the node's own is served under the node's name and tag,
    /// with the formats its manifest declares.
    #[tokio::test]
    async fn a_service_of_the_nodes_own_gives_its_response() {
        let messenger = mock_messenger().await;
        let mut endpoint = ServiceMessenger::listen(
            &messenger,
            CORE_NODE,
            INSTANCE,
            SenderTarget::node("arm", "v1").expect("a target"),
            "set_gain",
        )
        .await
        .expect("the service listens");
        tokio::spawn(async move {
            let _ = endpoint
                .handle_requests(|context| {
                    let request = codec(r#"{ value: "i32" }"#)
                        .decode(context.message().payload_bytes().as_ref())
                        .expect("the request decodes");
                    let answer = Ok(payload(
                        r#"{ current_value: "i32" }"#,
                        &json!({"current_value": request["value"]}),
                    ));
                    async move { answer }
                })
                .await;
        });
        let mut out = Vec::new();

        run(
            &member_call("set_gain", &["value=-4"]),
            &messenger,
            &mut presses(0),
            &mut out,
        )
        .await
        .expect("the service responds");

        assert_eq!(
            lines(&out),
            [json!({"outcome": "completed", "response": {"current_value": -4}})]
        );
    }

    /// An error reply of a service is a refusal by its provider.
    #[tokio::test]
    async fn an_error_reply_is_a_refusal_with_its_kind_and_exit_code_3() {
        let messenger = mock_messenger().await;
        serve_check_move(&messenger, "motion", |_| Err(unreachable())).await;
        let mut out = Vec::new();

        let error = run(
            &member_call("check_move", &[JOINTS]),
            &messenger,
            &mut presses(0),
            &mut out,
        )
        .await
        .expect_err("the provider refuses");

        assert_eq!(error.exit_code(), CallEnd::Refused.exit_code());
        assert_eq!(
            error.to_string(),
            "`motion.check_move` refused (unreachable): no plan to the target"
        );
        assert_eq!(
            lines(&out),
            [json!({
                "outcome": "refused",
                "failure_kind": "unreachable",
                "message": "no plan to the target",
            })]
        );
    }

    /// An error reply with a kind that the member does not list breaks the
    /// contract of the provider, and is a refusal all the same.
    #[tokio::test]
    async fn an_error_reply_with_a_kind_the_member_does_not_list_is_a_refusal() {
        let messenger = mock_messenger().await;
        serve_check_move(&messenger, "motion", |_| Err(overheated())).await;
        let mut out = Vec::new();

        let error = run(
            &member_call("check_move", &[JOINTS]),
            &messenger,
            &mut presses(0),
            &mut out,
        )
        .await
        .expect_err("the provider refuses");

        assert_eq!(error.exit_code(), CallEnd::Refused.exit_code());
        assert_eq!(
            error.to_string(),
            "`motion.check_move` refused (overheated): the motors are too hot"
        );
        assert_eq!(lines(&out), [overheated_line("refused")]);
    }

    /// A goal that completes gives each feedback message, then its result.
    #[tokio::test]
    async fn a_goal_that_completes_gives_its_feedback_then_its_result_and_exit_code_0() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();

        let mut no_press = presses(0);
        let (ended, ()) = tokio::join!(run(&call, &messenger, &mut no_press, &mut out), async {
            let context = accept_move_to(&mut engine).await;
            for progress in [0.5, 1.0] {
                let feedback =
                    NonEmptyPayload::try_new(payload(FEEDBACK, &json!({"progress": progress})))
                        .expect("a feedback message");
                context
                    .publish_feedback(feedback)
                    .await
                    .expect("the feedback goes out");
            }
            context
                .complete(payload(RESULT, &json!({"reached": true})))
                .await
                .expect("the goal completes");
        });

        ended.expect("the goal completed");
        assert_eq!(
            lines(&out),
            [
                json!({"feedback": {"progress": 0.5}}),
                json!({"feedback": {"progress": 1.0}}),
                json!({"outcome": "completed", "result": {"reached": true}}),
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_goal_gives_its_kind_and_exit_code_3() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();

        let mut no_press = presses(0);
        let (ended, ()) = tokio::join!(run(&call, &messenger, &mut no_press, &mut out), async {
            next_goal(&mut engine)
                .await
                .refuse(unreachable())
                .await
                .expect("the goal is refused");
        });

        let error = ended.expect_err("the provider refuses");
        assert_eq!(error.exit_code(), CallEnd::Refused.exit_code());
        assert_eq!(lines(&out)[0]["outcome"], "refused");
        assert_eq!(lines(&out)[0]["failure_kind"], "unreachable");
    }

    #[tokio::test]
    async fn a_failed_goal_gives_its_kind_and_exit_code_4() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();

        let mut no_press = presses(0);
        let (ended, ()) = tokio::join!(run(&call, &messenger, &mut no_press, &mut out), async {
            let context = accept_move_to(&mut engine).await;
            context.fail(unreachable()).await.expect("the goal fails");
        });

        let error = ended.expect_err("the goal failed");
        assert_eq!(error.exit_code(), CallEnd::Failed.exit_code());
        assert_eq!(
            error.to_string(),
            "The goal of `motion.move_to` failed (unreachable): no plan to the target"
        );
        assert_eq!(
            lines(&out),
            [json!({
                "outcome": "failed",
                "failure_kind": "unreachable",
                "message": "no plan to the target",
            })]
        );
    }

    /// A goal refused or failed with a kind that the member does not list
    /// ends as the provider says, with the exit code of its end.
    #[tokio::test]
    async fn a_goal_that_ends_with_a_kind_the_member_does_not_list_keeps_its_end() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);

        let mut refused_out = Vec::new();
        let mut no_press = presses(0);
        let (refused, ()) = tokio::join!(
            run(&call, &messenger, &mut no_press, &mut refused_out),
            async {
                next_goal(&mut engine)
                    .await
                    .refuse(overheated())
                    .await
                    .expect("the goal is refused");
            }
        );
        let refused = refused.expect_err("the provider refuses");
        assert_eq!(refused.exit_code(), CallEnd::Refused.exit_code());
        assert_eq!(lines(&refused_out), [overheated_line("refused")]);

        let mut failed_out = Vec::new();
        let mut no_press = presses(0);
        let (failed, ()) = tokio::join!(
            run(&call, &messenger, &mut no_press, &mut failed_out),
            async {
                let context = accept_move_to(&mut engine).await;
                context.fail(overheated()).await.expect("the goal fails");
            }
        );
        let failed = failed.expect_err("the goal failed");
        assert_eq!(failed.exit_code(), CallEnd::Failed.exit_code());
        assert_eq!(
            failed.to_string(),
            "The goal of `motion.move_to` failed (overheated): the motors are too hot"
        );
        assert_eq!(lines(&failed_out), [overheated_line("failed")]);
    }

    /// A Ctrl-C sends the provider a cancel, and the command follows the
    /// goal to the end the provider gives it: a cancel, with its result.
    #[tokio::test]
    async fn a_ctrl_c_cancels_the_goal_and_gives_exit_code_5() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();
        let (press, mut presses) = presses_on_demand();

        let (ended, ()) = tokio::join!(run(&call, &messenger, &mut presses, &mut out), async {
            let context = accept_move_to(&mut engine).await;
            press.send(()).expect("the command reads the press");
            context.cancel_signal().await;
            assert_eq!(context.cancel_cause(), Some(CancelCause::Caller));
            context
                .complete_cancelled(
                    CancelCause::Caller.reason(),
                    payload(RESULT, &json!({"reached": false})),
                )
                .await
                .expect("the goal ends cancelled");
        });

        let error = ended.expect_err("the goal was cancelled");
        assert_eq!(error.exit_code(), CallEnd::Cancelled.exit_code());
        assert_eq!(
            error.to_string(),
            "The goal of `motion.move_to` was cancelled by its caller"
        );
        assert_eq!(
            lines(&out),
            [json!({
                "outcome": "cancelled",
                "reason": "cancelled by its caller",
                "result": {"reached": false},
            })]
        );
    }

    /// A second Ctrl-C ends the command at once with code 130, the end of
    /// the goal unknown.
    #[tokio::test]
    async fn a_second_ctrl_c_stops_at_once_with_exit_code_130() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();
        let (press, mut presses) = presses_on_demand();

        let (ended, _context) =
            tokio::join!(run(&call, &messenger, &mut presses, &mut out), async {
                let context = accept_move_to(&mut engine).await;
                press.send(()).expect("the command reads the first press");
                press.send(()).expect("the command reads the second press");
                context
            });

        let error = ended.expect_err("the second press stops the command");
        assert_eq!(error.exit_code(), 130);
        assert!(out.is_empty(), "no end to print");
    }

    /// A provider that drops the goal before it ends abandons it.
    #[tokio::test]
    async fn an_abandoned_goal_gives_exit_code_6() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger).await;
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();

        let mut no_press = presses(0);
        let (ended, ()) = tokio::join!(run(&call, &messenger, &mut no_press, &mut out), async {
            drop(accept_move_to(&mut engine).await);
        });

        let error = ended.expect_err("the goal was abandoned");
        assert_eq!(error.exit_code(), CallEnd::Abandoned.exit_code());
        assert_eq!(
            lines(&out),
            [json!({"outcome": "abandoned", "message": "the provider abandoned the goal"})]
        );
    }

    /// A provider that holds the end of a goal for no time gives an end that
    /// expired before the command asked for it.
    #[tokio::test]
    async fn a_goal_whose_end_expired_gives_exit_code_7() {
        let messenger = mock_messenger().await;
        let mut engine = move_to_provider(&messenger)
            .await
            .with_result_retention_grace(Duration::ZERO);
        let call = member_call("move_to", &[JOINTS]);
        let mut out = Vec::new();

        let mut no_press = presses(0);
        let (ended, ()) = tokio::join!(run(&call, &messenger, &mut no_press, &mut out), async {
            let context = accept_move_to(&mut engine).await;
            context
                .complete(payload(RESULT, &json!({"reached": true})))
                .await
                .expect("the goal completes");
        });

        let error = ended.expect_err("the end expired");
        assert_eq!(error.exit_code(), CallEnd::Expired.exit_code());
        assert_eq!(lines(&out)[0]["outcome"], "expired");
    }

    /// The goal of the refined member takes three joints: the command
    /// refuses another length before it sends anything.
    #[tokio::test]
    async fn a_goal_is_encoded_with_the_format_of_the_pinned_manifest() {
        let messenger = mock_messenger().await;
        let _engine = move_to_provider(&messenger).await;
        let mut out = Vec::new();

        let error = run(
            &member_call("move_to", &["joints=[0.1, 0.2]"]),
            &messenger,
            &mut presses(0),
            &mut out,
        )
        .await
        .expect_err("two joints do not fit the refined format");

        assert_eq!(error.exit_code(), 1);
        assert!(error.to_string().contains("joints"), "{error}");
    }

    #[test]
    fn a_topic_is_not_called() {
        let interfaces = InstanceInterfaces::from_documents(&documents()).expect("the interfaces");
        let selected = interfaces
            .select(None, "heartbeat", &[InterfaceKind::Topic])
            .expect("the topic");
        let Err(error) = MemberCall::new(&selected, &MessageArguments::default()) else {
            panic!("a topic has no call");
        };
        assert_eq!(
            error.to_string(),
            "`heartbeat` is a topic: `peppy node echo` prints its messages"
        );
    }
}
