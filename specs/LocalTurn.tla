---------------------------- MODULE LocalTurn ----------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS RunIds, PromptHashes, Calls, AskCeiling, CancelGrace

None == "NONE"
ASSUME /\ None \notin RunIds
       /\ None \notin PromptHashes
       /\ AskCeiling \in Nat /\ AskCeiling > 0
       /\ CancelGrace \in Nat /\ CancelGrace > 0

VARIABLES phase, current, prompts, settled, dispatched, frozen, age, closing

vars == <<phase, current, prompts, settled, dispatched, frozen, age, closing>>

Init ==
    /\ phase = "Idle"
    /\ current = None
    /\ prompts = [r \in RunIds |-> None]
    /\ settled = {}
    /\ dispatched = [r \in RunIds |-> [c \in Calls |-> 0]]
    /\ frozen = {}
    /\ age = 0
    /\ closing = FALSE

Submit(r, p) ==
    /\ ~closing
    /\ phase = "Idle"
    /\ prompts[r] = None
    /\ prompts' = [prompts EXCEPT ![r] = p]
    /\ current' = r
    /\ phase' = "Running"
    /\ UNCHANGED <<settled, dispatched, frozen, age, closing>>

Replay(r, p) ==
    /\ r \in settled
    /\ prompts[r] = p
    /\ UNCHANGED vars

RaiseAsk ==
    /\ phase = "Running"
    /\ phase' = "AwaitingAsk"
    /\ UNCHANGED <<current, prompts, settled, dispatched, frozen, age, closing>>

ResolveAsk ==
    /\ phase = "AwaitingAsk"
    /\ phase' = "Running"
    /\ age' = 0
    /\ UNCHANGED <<current, prompts, settled, dispatched, frozen, closing>>

Unattended == age = AskCeiling /\ ResolveAsk

(* One distinct call per ordinal. Dispatch requires prior authorization. *)
Dispatch(c) ==
    /\ phase = "Running"
    /\ dispatched[current][c] = 0
    /\ dispatched' = [dispatched EXCEPT ![current][c] = @ + 1]
    /\ UNCHANGED <<phase, current, prompts, settled, frozen, age, closing>>

Cancel ==
    /\ phase \in {"Running", "AwaitingAsk"}
    /\ phase' = "Cancelling"
    /\ frozen' = {c \in Calls : dispatched[current][c] > 0}
    /\ age' = 0
    /\ UNCHANGED <<current, prompts, settled, dispatched>>

RequestCancel == Cancel /\ UNCHANGED closing

Exit ==
    /\ ~closing
    /\ closing' = TRUE
    /\ IF phase \in {"Running", "AwaitingAsk"}
       THEN Cancel
       ELSE UNCHANGED <<phase, current, prompts, settled, dispatched, frozen, age>>

Settle ==
    /\ phase \in {"Running", "Cancelling"}
    /\ settled' = settled \cup {current}
    /\ phase' = "Idle"
    /\ current' = None
    /\ frozen' = {}
    /\ age' = 0
    /\ UNCHANGED <<prompts, dispatched, closing>>

FinishCancel == phase = "Cancelling" /\ age = CancelGrace /\ Settle

LoseWriter ==
    /\ phase \in {"Running", "AwaitingAsk", "Cancelling"}
    /\ phase' = "Interrupted"
    /\ closing' = TRUE
    /\ age' = 0
    /\ frozen' = {c \in Calls : dispatched[current][c] > 0}
    /\ UNCHANGED <<current, prompts, settled, dispatched>>

Tick ==
    /\ \/ (phase = "AwaitingAsk" /\ age < AskCeiling)
       \/ (phase = "Cancelling" /\ age < CancelGrace)
    /\ age' = age + 1
    /\ UNCHANGED <<phase, current, prompts, settled, dispatched, frozen, closing>>

Next ==
    \/ \E r \in RunIds, p \in PromptHashes : Submit(r, p) \/ Replay(r, p)
    \/ RaiseAsk
    \/ ResolveAsk
    \/ \E c \in Calls : Dispatch(c)
    \/ RequestCancel
    \/ Exit
    \/ Settle
    \/ LoseWriter
    \/ Tick
    \/ (closing /\ phase \in {"Idle", "Interrupted"} /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Tick) /\ WF_vars(Unattended) /\ WF_vars(FinishCancel)

TypeOK ==
    /\ phase \in {"Idle", "Running", "AwaitingAsk", "Cancelling", "Interrupted"}
    /\ current \in RunIds \cup {None}
    /\ prompts \in [RunIds -> PromptHashes \cup {None}]
    /\ settled \subseteq RunIds
    /\ dispatched \in [RunIds -> [Calls -> 0..2]]
    /\ frozen \subseteq Calls
    /\ age \in 0..(AskCeiling + CancelGrace)
    /\ closing \in BOOLEAN

AtMostOnePendingTurn ==
    /\ ((phase = "Idle") <=> (current = None))
    /\ {r \in RunIds : prompts[r] # None} \ settled =
        (IF current = None THEN {} ELSE {current})

NoDuplicateEffects ==
    \A r \in RunIds, c \in Calls : dispatched[r][c] <= 1

NoDispatchAfterCancel ==
    phase \in {"Cancelling", "Interrupted"} =>
        frozen = {c \in Calls : dispatched[current][c] > 0}

ExitStopsAdmission == closing => phase \in {"Idle", "Cancelling", "Interrupted"}

AskEventuallyResolves == (phase = "AwaitingAsk") ~> (phase # "AwaitingAsk")
CancelEventuallyFinishes == (phase = "Cancelling") ~> (phase \in {"Idle", "Interrupted"})
ExitEventuallyDrains == closing ~> (phase \in {"Idle", "Interrupted"})
=============================================================================
