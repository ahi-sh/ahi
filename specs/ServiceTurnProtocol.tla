------------------------- MODULE ServiceTurnProtocol -------------------------
(*
 * Formal TLA+ model of the `ahi serve` single-session turn concurrency protocol
 * implemented in `src/service/mod.rs` and exercised under seeded schedules in
 * `tests/dst.rs`.
 *
 * Bounded relative age counters (`askAge`, `cancelAge`, `shutdownAge`) keep the
 * reachable state graph finite without cutting off temporal liveness checks.
 *)

EXTENDS Naturals, FiniteSets

CONSTANTS
    RunIds,        \* Finite set of caller-supplied run identifiers
    PromptHashes,  \* Finite set of SHA-256 prompt hashes
    SubIds,        \* Finite set of subscriber identifiers
    AskCeiling,    \* Mirrors ASK_CEILING (600s in production)
    CancelGrace,   \* Mirrors CANCEL_GRACE (3s in production)
    ShutdownGrace  \* Mirrors GRACE (5s in production)

NoRun == "NONE_RUN"
NoPrompt == "NONE_PROMPT"

ASSUME
    /\ AskCeiling \in Nat /\ AskCeiling > 0
    /\ CancelGrace \in Nat /\ CancelGrace > 0
    /\ ShutdownGrace \in Nat /\ ShutdownGrace > 0
    /\ NoRun \notin RunIds
    /\ NoPrompt \notin PromptHashes

VARIABLES
    phase,             \* "Idle" | "Running" | "AwaitingAsk" | "Cancelling"
    activeRun,         \* RunIds \cup {NoRun}
    activePrompt,      \* PromptHashes \cup {NoPrompt}
    completedRuns,     \* [RunIds -> PromptHashes \cup {NoPrompt}]
    executedRuns,      \* SUBSET RunIds (runs that committed a side effect)
    effectsAfterCancel,\* BOOLEAN (latches TRUE if an effect occurs after cancel)
    subscribers,       \* SUBSET SubIds (currently attached subscribers)
    lagged,            \* SUBSET SubIds (dropped subscribers evicted on overflow)
    shuttingDown,      \* BOOLEAN
    askAge,            \* 0..AskCeiling
    cancelAge,         \* 0..CancelGrace
    shutdownAge        \* 0..ShutdownGrace

vars == <<
    phase, activeRun, activePrompt, completedRuns, executedRuns,
    effectsAfterCancel, subscribers, lagged, shuttingDown,
    askAge, cancelAge, shutdownAge
>>

TypeOK ==
    /\ phase \in {"Idle", "Running", "AwaitingAsk", "Cancelling"}
    /\ activeRun \in RunIds \cup {NoRun}
    /\ activePrompt \in PromptHashes \cup {NoPrompt}
    /\ completedRuns \in [RunIds -> PromptHashes \cup {NoPrompt}]
    /\ executedRuns \in SUBSET RunIds
    /\ effectsAfterCancel \in BOOLEAN
    /\ subscribers \in SUBSET SubIds
    /\ lagged \in SUBSET SubIds
    /\ shuttingDown \in BOOLEAN
    /\ askAge \in 0..AskCeiling
    /\ cancelAge \in 0..CancelGrace
    /\ shutdownAge \in 0..ShutdownGrace

Init ==
    /\ phase = "Idle"
    /\ activeRun = NoRun
    /\ activePrompt = NoPrompt
    /\ completedRuns = [r \in RunIds |-> NoPrompt]
    /\ executedRuns = {}
    /\ effectsAfterCancel = FALSE
    /\ subscribers = {}
    /\ lagged = {}
    /\ shuttingDown = FALSE
    /\ askAge = 0
    /\ cancelAge = 0
    /\ shutdownAge = 0

(* Submit a fresh turn when the session is Idle and not shutting down.
 * Idempotent replays of completed runs (same run_id + prompt_sha256) are pure
 * reads that do not mutate session state or re-execute effects. *)
Submit(r, p) ==
    /\ ~shuttingDown
    /\ phase = "Idle"
    /\ completedRuns[r] = NoPrompt
    /\ phase' = "Running"
    /\ activeRun' = r
    /\ activePrompt' = p
    /\ askAge' = 0
    /\ cancelAge' = 0
    /\ UNCHANGED <<completedRuns, executedRuns, effectsAfterCancel,
                   subscribers, lagged, shuttingDown, shutdownAge>>

(* Idempotent replay of an already completed run with matching prompt hash. *)
ReplayCompleted(r, p) ==
    /\ ~shuttingDown
    /\ completedRuns[r] = p
    /\ UNCHANGED vars

(* Active running turn pauses for operator approval (`ask` event). *)
RaiseAsk ==
    /\ phase = "Running"
    /\ ~shuttingDown
    /\ phase' = "AwaitingAsk"
    /\ askAge' = 0
    /\ UNCHANGED <<activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, subscribers, lagged, shuttingDown,
                   cancelAge, shutdownAge>>

(* Attached subscriber answers an open ask (approve or deny). *)
AnswerAsk(s) ==
    /\ phase = "AwaitingAsk"
    /\ s \in subscribers
    /\ phase' = "Running"
    /\ askAge' = 0
    /\ UNCHANGED <<activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, subscribers, lagged, shuttingDown,
                   cancelAge, shutdownAge>>

(* Unattended resolution: either all subscribers left or ASK_CEILING elapsed. *)
ResolveUnattended ==
    /\ phase = "AwaitingAsk"
    /\ (subscribers = {} \/ askAge >= AskCeiling)
    /\ phase' = "Running"
    /\ askAge' = 0
    /\ UNCHANGED <<activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, subscribers, lagged, shuttingDown,
                   cancelAge, shutdownAge>>

(* Active running turn commits an authorized side effect (at most once per run). *)
CommitEffect ==
    /\ phase = "Running"
    /\ activeRun # NoRun
    /\ activeRun \notin executedRuns
    /\ executedRuns' = executedRuns \cup {activeRun}
    /\ UNCHANGED <<phase, activeRun, activePrompt, completedRuns,
                   effectsAfterCancel, subscribers, lagged, shuttingDown,
                   askAge, cancelAge, shutdownAge>>

(* Active running turn completes and persists its result document. *)
CompleteTurn ==
    /\ phase = "Running"
    /\ activeRun # NoRun
    /\ completedRuns' = [completedRuns EXCEPT ![activeRun] = activePrompt]
    /\ phase' = "Idle"
    /\ activeRun' = NoRun
    /\ activePrompt' = NoPrompt
    /\ askAge' = 0
    /\ cancelAge' = 0
    /\ UNCHANGED <<executedRuns, effectsAfterCancel, subscribers, lagged,
                   shuttingDown, shutdownAge>>

(* Client requests cancellation of a running or ask-blocked turn. *)
CancelTurn ==
    /\ phase \in {"Running", "AwaitingAsk"}
    /\ phase' = "Cancelling"
    /\ askAge' = 0
    /\ cancelAge' = 0
    /\ UNCHANGED <<activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, subscribers, lagged, shuttingDown,
                   shutdownAge>>

(* Cancelled turn finishes within or at CANCEL_GRACE and closes the turn. *)
FinishCancel ==
    /\ phase = "Cancelling"
    /\ cancelAge >= CancelGrace
    /\ completedRuns' = [completedRuns EXCEPT ![activeRun] = activePrompt]
    /\ phase' = "Idle"
    /\ activeRun' = NoRun
    /\ activePrompt' = NoPrompt
    /\ cancelAge' = 0
    /\ UNCHANGED <<executedRuns, effectsAfterCancel, subscribers, lagged,
                   shuttingDown, askAge, shutdownAge>>

(* Subscriber connects or reconnects (clearing any prior lag marker). *)
Subscribe(s) ==
    /\ ~shuttingDown
    /\ s \notin subscribers
    /\ subscribers' = subscribers \cup {s}
    /\ lagged' = lagged \ {s}
    /\ UNCHANGED <<phase, activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, shuttingDown, askAge, cancelAge,
                   shutdownAge>>

(* Subscriber disconnects cleanly. *)
Unsubscribe(s) ==
    /\ s \in subscribers
    /\ subscribers' = subscribers \ {s}
    /\ UNCHANGED <<phase, activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, lagged, shuttingDown, askAge,
                   cancelAge, shutdownAge>>

(* Slow subscriber falls SUBSCRIBER_CAPACITY events behind and is evicted. *)
LagSubscriber(s) ==
    /\ s \in subscribers
    /\ subscribers' = subscribers \ {s}
    /\ lagged' = lagged \cup {s}
    /\ UNCHANGED <<phase, activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, shuttingDown, askAge, cancelAge,
                   shutdownAge>>

(* Daemon initiates graceful shutdown; any active turn transitions to Cancelling. *)
BeginShutdown ==
    /\ ~shuttingDown
    /\ shuttingDown' = TRUE
    /\ shutdownAge' = 0
    /\ IF phase \in {"Running", "AwaitingAsk"} THEN
           /\ phase' = "Cancelling"
           /\ askAge' = 0
           /\ cancelAge' = 0
       ELSE
           /\ UNCHANGED <<phase, askAge, cancelAge>>
    /\ UNCHANGED <<activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, subscribers, lagged>>

(* Graceful shutdown timeout forces any lingering cancelled turn to close. *)
ForceDrainShutdown ==
    /\ shuttingDown
    /\ phase # "Idle"
    /\ shutdownAge >= ShutdownGrace
    /\ completedRuns' = [completedRuns EXCEPT ![activeRun] = activePrompt]
    /\ phase' = "Idle"
    /\ activeRun' = NoRun
    /\ activePrompt' = NoPrompt
    /\ askAge' = 0
    /\ cancelAge' = 0
    /\ UNCHANGED <<executedRuns, effectsAfterCancel, subscribers, lagged,
                   shuttingDown, shutdownAge>>

(* Bounded logical clock tick advancing only active timers. *)
Tick ==
    /\ (phase = "AwaitingAsk" /\ askAge < AskCeiling)
       \/ (phase = "Cancelling" /\ cancelAge < CancelGrace)
       \/ (shuttingDown /\ phase # "Idle" /\ shutdownAge < ShutdownGrace)
    /\ askAge' = IF phase = "AwaitingAsk" /\ askAge < AskCeiling
                 THEN askAge + 1 ELSE askAge
    /\ cancelAge' = IF phase = "Cancelling" /\ cancelAge < CancelGrace
                    THEN cancelAge + 1 ELSE cancelAge
    /\ shutdownAge' = IF shuttingDown /\ phase # "Idle" /\ shutdownAge < ShutdownGrace
                      THEN shutdownAge + 1 ELSE shutdownAge
    /\ UNCHANGED <<phase, activeRun, activePrompt, completedRuns, executedRuns,
                   effectsAfterCancel, subscribers, lagged, shuttingDown>>

Next ==
    \/ \E r \in RunIds, p \in PromptHashes: Submit(r, p) \/ ReplayCompleted(r, p)
    \/ RaiseAsk
    \/ \E s \in SubIds: AnswerAsk(s) \/ Subscribe(s) \/ Unsubscribe(s) \/ LagSubscriber(s)
    \/ ResolveUnattended
    \/ CommitEffect
    \/ CompleteTurn
    \/ CancelTurn
    \/ FinishCancel
    \/ BeginShutdown
    \/ ForceDrainShutdown
    \/ Tick

Fairness ==
    /\ WF_vars(Tick)
    /\ WF_vars(ResolveUnattended)
    /\ WF_vars(FinishCancel)
    /\ WF_vars(ForceDrainShutdown)

Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
(* Safety Invariants *)

AtMostOneActiveTurn ==
    (phase = "Idle") <=> (activeRun = NoRun /\ activePrompt = NoPrompt)

NoDuplicateEffects ==
    activeRun # NoRun => completedRuns[activeRun] = NoPrompt

NoEffectAfterCancel ==
    ~effectsAfterCancel

SubscriberDisjointness ==
    subscribers \cap lagged = {}

ShutdownCancelsActiveTurn ==
    shuttingDown => phase \in {"Idle", "Cancelling"}

(* Temporal Liveness Properties *)

AskEventuallyResolves ==
    (phase = "AwaitingAsk") ~> (phase # "AwaitingAsk")

CancelEventuallyFinishes ==
    (phase = "Cancelling") ~> (phase = "Idle")

ShutdownEventuallyDrains ==
    shuttingDown ~> (phase = "Idle")

=============================================================================
