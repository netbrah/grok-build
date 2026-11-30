--------------------------- MODULE TraceEvalR15 ---------------------------
(* evaluates the r15 invariants on the last state of the two h1 traces of       *)
(* 38d6c8d8 (FC_h1_noorph__NFC_ScopedAny, len 5; FC_h1__NoForeignMinterAfter-  *)
(* ProjectedSwitch, len 9), and the len-9 projection step under both owner rules*)
EXTENDS Naturals, Sequences, TLC
CONSTANTS FIX
VARIABLE x
It(o, m, c, p) == [own |-> o, mint |-> m, ct |-> c, pre |-> p, tag |-> FALSE, mtag |-> "none", neut |-> FALSE, open |-> FALSE]
Wi(o, m, c, p) == [own |-> o, mint |-> m, pre |-> p, tag |-> FALSE, ct |-> c, sown |-> o, sct |-> c,
                    neut |-> FALSE, open |-> FALSE, mtag |-> "none"]
NoPj == [t0lost |-> FALSE, t0kept |-> FALSE, orphKept |-> FALSE, gateBypass |-> FALSE]
CS(cv, ep, w, h) == INSTANCE CipherSwitch WITH MODELS <- {"c1", "c2", "g1"}, CLAUDE <- {"c1", "c2"},
   AZ <- {"g1"}, H1 <- TRUE, H2 <- "off", R8 <- "off", DOOM <- TRUE, PRE <- TRUE, AZKEEP <- FALSE,
   MUT <- "none", OWNERFIX <- FIX, POLICY <- "switch", PEND <- "mem", CRASH <- FALSE, SIDE <- FALSE,
   LEGACY <- FALSE, GATE <- FALSE, PINCASE <- "untagged", PROV400 <- FALSE, P5INIT <- FALSE,
   NEUT <- FALSE, INITCASE <- "none", FAM3 <- FALSE, PFAIL <- FALSE, CLEARALL <- TRUE, SIDEHOOK <- FALSE,
   MaxItems <- 3, MaxSends <- 4, MaxSwitch <- 3,
   cur <- cv, inTurn <- TRUE, hist <- h, epoch <- ep, lastAct <- "send", wire <- w, sends <- 1,
   switches <- 1, resumes <- 0, didWork <- FALSE, pend <- FALSE, projFor <- cv, pj <- NoPj,
   errs <- 0, wipes <- 0, drops3 <- 0, dur <- h, fails <- 0
\* len 5, state 5: MidSwitch c1->c2 then Send; wire = c1/c1+ct (pre), epoch unproj
W5 == <<Wi("c1", "c1", TRUE, TRUE)>>
H5 == <<It("c1", "c1", TRUE, TRUE)>>
\* len 9, state 9: after the projected Switch c1->c2; wire = none/c1+ct (pre), c2/c2+ct (pre)
W9 == <<Wi("none", "c1", TRUE, TRUE), Wi("c2", "c2", TRUE, TRUE)>>
H9 == <<It("none", "c1", TRUE, TRUE), It("c2", "c2", TRUE, TRUE)>>
ASSUME PrintT(<<"FIX", FIX>>)
ASSUME PrintT(<<"len5", "NFC_ScopedAny", CS("c2", "unproj", W5, H5)!NFC_ScopedAny,
                "NFC_R15", CS("c2", "unproj", W5, H5)!NFC_R15,
                "CarveB", CS("c2", "unproj", W5, H5)!CarveB(W5[1])>>)
ASSUME PrintT(<<"len9", "NFC_ScopedAny", CS("c2", "proj", W9, H9)!NFC_ScopedAny,
                "NFC_R15", CS("c2", "proj", W9, H9)!NFC_R15,
                "CarveB", CS("c2", "proj", W9, H9)!CarveB(W9[1]),
                "NoForeignMinterAfterProjectedSwitch", CS("c2", "proj", W9, H9)!NoForeignMinterAfterProjectedSwitch>>)
\* len 9, state 7: the Switch c1->c2 projects hist [none/c1+ct, c2/c2+ct] (= H9)
ASSUME PrintT(<<"len9 state7", "orphan ct after Project", CS("c2", "proj", W9, H9)!Project(H9, "c2")[1].ct,
                "POwner", CS("c2", "proj", W9, H9)!POwner(H9, 1),
                "facts", CS("c2", "proj", W9, H9)!ProjFacts(H9, "c2")>>)
Init == x = 0
Next == UNCHANGED x
=============================================================================
