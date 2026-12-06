-- Core definitions and transition system for SACE's content-addressed test cache (Model 40).
namespace SACE.TestCache
open Classical

universe u

structure Snapshot (Pkg Ver : Type u) where
  version    : Pkg → Ver
  deps       : Pkg → Pkg → Prop
  globalRoot : Pkg → Prop
  unresolved : Pkg → Prop

inductive TestScope (Pkg : Type u) where
  | unscoped
  | targeted (pkgs : Pkg → Prop)

structure ExecContext (Cmd Argv EnvFp Toolchain : Type u) where
  cmd            : Cmd
  argv           : Argv
  envFp          : EnvFp
  toolchainVer   : Toolchain
  checkoutClean  : Bool
  noCache        : Bool
  suiteCacheable : Bool

structure TestRequest (Pkg Cmd Argv EnvFp Toolchain : Type u) where
  scope : TestScope Pkg
  ctx   : ExecContext Cmd Argv EnvFp Toolchain

inductive ReachableDep {Pkg : Type u} (deps : Pkg → Pkg → Prop) : Pkg → Pkg → Prop where
  | refl (p : Pkg) : ReachableDep deps p p
  | step {p q r : Pkg} : deps p q → ReachableDep deps q r → ReachableDep deps p r

structure EffectiveInputs (Pkg Ver Cmd Argv EnvFp Toolchain : Type u) where
  scope        : TestScope Pkg
  cmd          : Cmd
  argv         : Argv
  envFp        : EnvFp
  toolchainVer : Toolchain
  closureVers  : Pkg → Ver → Prop

structure CacheEntry where
  passed   : Bool
  timedOut : Bool

structure ExecutionRecord (Pkg Ver Cmd Argv EnvFp Toolchain : Type u) where
  req      : TestRequest Pkg Cmd Argv EnvFp Toolchain
  snap     : Snapshot Pkg Ver
  passed   : Bool
  timedOut : Bool

abbrev CacheKey := @EffectiveInputs
abbrev Cache (Pkg Ver Cmd Argv EnvFp Toolchain : Type u) :=
  CacheKey Pkg Ver Cmd Argv EnvFp Toolchain → Option CacheEntry

structure State (Pkg Ver Cmd Argv EnvFp Toolchain : Type u) where
  cache     : Cache Pkg Ver Cmd Argv EnvFp Toolchain
  executed  : List (ExecutionRecord Pkg Ver Cmd Argv EnvFp Toolchain)
  committed : List (TestRequest Pkg Cmd Argv EnvFp Toolchain × Snapshot Pkg Ver)

section Defs
variable {Pkg Ver Cmd Argv EnvFp Toolchain : Type u}

theorem ReachableDep.trans {deps : Pkg → Pkg → Prop} {a b c : Pkg}
    (hab : ReachableDep deps a b) (hbc : ReachableDep deps b c) : ReachableDep deps a c := by
  induction hab with
  | refl => exact hbc
  | step e _ ih => exact .step e (ih hbc)

def transitiveClosure (pkgs : Pkg → Prop) (deps : Pkg → Pkg → Prop) : Pkg → Prop :=
  fun q => ∃ p, pkgs p ∧ ReachableDep deps p q

def isUnscoped : TestScope Pkg → Prop
  | .unscoped => True
  | .targeted pkgs => ¬ ∃ p, pkgs p

def scopeTransitiveClosure (scope : TestScope Pkg) (deps : Pkg → Pkg → Prop) : Pkg → Prop :=
  match scope with
  | .unscoped => fun _ => True
  | .targeted pkgs => transitiveClosure pkgs deps

def hasUnresolvedInClosure (scope : TestScope Pkg) (snap : Snapshot Pkg Ver) : Prop :=
  match scope with
  | .unscoped => False
  | .targeted pkgs => ∃ p, transitiveClosure pkgs snap.deps p ∧ snap.unresolved p

def fullUniverse : Pkg → Prop := fun _ => True

def effectiveClosure (scope : TestScope Pkg) (snap : Snapshot Pkg Ver) : Pkg → Prop :=
  fun p =>
    isUnscoped scope ∨
    hasUnresolvedInClosure scope snap ∨
    scopeTransitiveClosure scope snap.deps p ∨
    snap.globalRoot p

def restrictedVersions (closure : Pkg → Prop) (ver : Pkg → Ver) : Pkg → Ver → Prop :=
  fun p v => closure p ∧ ver p = v

def effectiveInputs (req : TestRequest Pkg Cmd Argv EnvFp Toolchain) (snap : Snapshot Pkg Ver) :
    EffectiveInputs Pkg Ver Cmd Argv EnvFp Toolchain :=
  ⟨req.scope, req.ctx.cmd, req.ctx.argv, req.ctx.envFp, req.ctx.toolchainVer,
    restrictedVersions (effectiveClosure req.scope snap) snap.version⟩

def cacheKey (req : TestRequest Pkg Cmd Argv EnvFp Toolchain) (snap : Snapshot Pkg Ver) :
    CacheKey Pkg Ver Cmd Argv EnvFp Toolchain :=
  effectiveInputs req snap

def eligibleForCache (ctx : ExecContext Cmd Argv EnvFp Toolchain) : Bool :=
  ctx.checkoutClean && !ctx.noCache && ctx.suiteCacheable

def entryCacheable (r : ExecutionRecord Pkg Ver Cmd Argv EnvFp Toolchain) : Bool :=
  r.passed && !r.timedOut && eligibleForCache r.req.ctx

def lookup (cache : Cache Pkg Ver Cmd Argv EnvFp Toolchain)
    (req : TestRequest Pkg Cmd Argv EnvFp Toolchain) (snap : Snapshot Pkg Ver) : Option CacheEntry :=
  if eligibleForCache req.ctx then cache (cacheKey req snap) else none

noncomputable def store (cache : Cache Pkg Ver Cmd Argv EnvFp Toolchain)
    (r : ExecutionRecord Pkg Ver Cmd Argv EnvFp Toolchain) : Cache Pkg Ver Cmd Argv EnvFp Toolchain :=
  if entryCacheable r then
    fun k => if k = cacheKey r.req r.snap then some ⟨r.passed, r.timedOut⟩ else cache k
  else cache

inductive Reachable : State Pkg Ver Cmd Argv EnvFp Toolchain → Prop where
  | init : Reachable ⟨fun _ => none, [], []⟩
  | execute {s} (_ : Reachable s) (r : ExecutionRecord Pkg Ver Cmd Argv EnvFp Toolchain) :
      Reachable ⟨store s.cache r, r :: s.executed, s.committed⟩
  | evict {s} (_ : Reachable s) (k0 : CacheKey Pkg Ver Cmd Argv EnvFp Toolchain) :
      Reachable ⟨fun k => if k = k0 then none else s.cache k, s.executed, s.committed⟩
  | commitFromPass {s} (_ : Reachable s) (req : TestRequest Pkg Cmd Argv EnvFp Toolchain)
      (snap : Snapshot Pkg Ver) (r : ExecutionRecord Pkg Ver Cmd Argv EnvFp Toolchain)
      (_ : r ∈ s.executed) (_ : r.passed = true ∧ r.timedOut = false)
      (_ : effectiveInputs req snap = effectiveInputs r.req r.snap) :
      Reachable ⟨s.cache, s.executed, (req, snap) :: s.committed⟩
  | commitFromHit {s} (_ : Reachable s) (req : TestRequest Pkg Cmd Argv EnvFp Toolchain)
      (snap : Snapshot Pkg Ver) (e : CacheEntry) (_ : lookup s.cache req snap = some e) :
      Reachable ⟨s.cache, s.executed, (req, snap) :: s.committed⟩

def StateInvariant (s : State Pkg Ver Cmd Argv EnvFp Toolchain) : Prop :=
  (∀ k e, s.cache k = some e → e.passed = true ∧ e.timedOut = false ∧
    ∃ r ∈ s.executed, r.passed = true ∧ r.timedOut = false ∧ r.req.ctx.checkoutClean = true ∧
      r.req.ctx.noCache = false ∧ r.req.ctx.suiteCacheable = true ∧ cacheKey r.req r.snap = k) ∧
  (∀ p ∈ s.committed, ∃ r ∈ s.executed, r.passed = true ∧ r.timedOut = false ∧
    effectiveInputs p.1 p.2 = effectiveInputs r.req r.snap)

end Defs
end SACE.TestCache
