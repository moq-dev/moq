--------------------------------------------------------------------------------
-- The rule as it runs: staying on the next hop in use still settles.
--
-- The router does not break ties by one fixed order. Among the candidates of
-- least rank and mark it keeps the one from the next hop in use, and only
-- otherwise picks by its fixed tie-break (`order`). So the theorem `Increasing`
-- applies does not cover it: which of two equal routes a node settles on depends
-- on which came first, and the stable state is not unique.
--
-- This module runs that rule on any finite network, from any state, and shows it
-- settles (`settles`), then that every state it can settle in holds the same rank
-- and mark at every node as any other (`same-keys`), the fixed point of the fixed
-- order among them. It assumes nothing of the tie-break past the next hop in use:
-- a node may pick any candidate of least rank and mark there, differently each
-- time, so `order`'s path length, neighbour, and session are one such choice.
--
-- What the rule needs is that a height under the rank, a natural number, grows
-- strictly across every hop (`strict`), and that a lower rank and mark never has
-- a greater height (`key-height`). The run is asynchronous: a node acts at times
-- of its own choosing, reading its own selection as it stands and each
-- neighbour's as it stood at some earlier time, delayed, reordered, or repeated.
-- It needs every node to keep acting (`fair`) and, for any moment, every read to
-- come eventually from after it (`fresh`): over an ordered, reliable session, a
-- node hears each neighbour's latest selection once its messages are delivered.
--------------------------------------------------------------------------------

open import Data.Bool.Base using (Bool; true; false)
open import Data.Fin.Base using (Fin; zero; suc)
open import Data.Maybe.Base using (Maybe; nothing; just)
open import Data.Nat.Base using (ℕ; zero; suc; _≤_; _<_; _≤′_; ≤′-refl; ≤′-step; _⊔_; z≤n; s≤s)
open import Data.Product.Base using (_×_; _,_; ∃-syntax; proj₁; proj₂)
open import Relation.Binary.PropositionalEquality using (_≡_; refl; sym; trans; cong; subst)

open import Order

module Sticky
  -- The nodes.
  (n : ℕ)
  -- What a route carries, its rank and mark (`key`), ordered, and a height under it.
  {W K : Set} (OK : Ordered K) (key : W → K) (height : W → ℕ)
  (key-height : ∀ {v w} → Ordered._≤_ OK (key v) (key w) → height v ≤ height w)
  -- A node's own route, if any, and what it takes from what a neighbour holds.
  (own : Fin n → Maybe W)
  (offer : Fin n → Fin n → W → Maybe W)
  -- Every hop raises the height.
  (strict : ∀ {i j v w} → offer i j v ≡ just w → height v < height w)
  where

open import Data.Empty using (⊥; ⊥-elim)
open import Data.Maybe.Properties using (just-injective)
import Data.Nat.Properties as ℕ
open import Data.Product.Properties using (,-injectiveˡ; ,-injectiveʳ)
open import Data.Sum.Base using (_⊎_; inj₁; inj₂; swap)
open import Data.Unit.Base using (⊤; tt)
open import Relation.Nullary.Decidable.Core using (Dec; yes; no)
open import Relation.Nullary.Negation.Core using (¬_; contradiction)

private
  module OK = Ordered OK

infix 4 _≼_
_≼_ : K → K → Set
_≼_ = OK._≤_

------------------------------------------------------------------------
-- Heights and keys

-- A greater height has a greater key.
height-key : ∀ {v w} → height v < height w → key v ≼ key w
height-key {v} {w} h< with OK.total (key v) (key w)
... | inj₁ v≼w = v≼w
... | inj₂ w≼v = contradiction (key-height w≼v) (ℕ.<⇒≱ h<)

------------------------------------------------------------------------
-- Selections

-- Where a node takes a route from: itself, or a neighbour.
Src : Set
Src = Maybe (Fin n)

-- What a node holds: nothing, or the route it took and where from.
Sel : Set
Sel = Maybe (Src × W)

-- What node i takes from neighbour j holding `y`.
heard : Fin n → Fin n → Sel → Maybe W
heard i j nothing        = nothing
heard i j (just (_ , v)) = offer i j v

-- Node i's candidates, its neighbours holding `y`.
cand : Fin n → (Fin n → Sel) → Src → Maybe W
cand i y nothing  = own i
cand i y (just j) = heard i j (y j)

-- Node i, holding `cur`, with candidates `c`, may move to: none when it has
-- none; otherwise a candidate of least key, the one from the next hop in use
-- whenever that one is of least key.
data Picks (c : Src → Maybe W) (cur : Sel) : Sel → Set where
  none : (∀ s → c s ≡ nothing) → Picks c cur nothing
  pick : ∀ {s w} → c s ≡ just w →
         (∀ s' {w'} → c s' ≡ just w' → key w ≼ key w') →
         (∀ s' {v w'} → cur ≡ just (s' , v) → c s' ≡ just w' → key w' ≡ key w → s ≡ s') →
         Picks c cur (just (s , w))

-- A state the rule leaves as it is.
Stable : (Fin n → Sel) → Set
Stable y = ∀ i → Picks (cand i y) (y i) (y i)

-- Holding a candidate of least key, or nothing with none.
Least : (Src → Maybe W) → Sel → Set
Least c nothing        = ∀ s → c s ≡ nothing
Least c (just (s , w)) = c s ≡ just w × (∀ s' {w'} → c s' ≡ just w' → key w ≼ key w')

-- Every node holding a candidate of least key: a state the sticky rule leaves as
-- it is, or the fixed order's fixed point.
Optimal : (Fin n → Sel) → Set
Optimal y = ∀ i → Least (cand i y) (y i)

picks-least : ∀ {c cur r} → Picks c cur r → Least c r
picks-least (none empty)      = empty
picks-least (pick eq least _) = eq , least

stable-optimal : ∀ {y} → Stable y → Optimal y
stable-optimal stable i = picks-least (stable i)

-- Candidates read a neighbour only through what it holds.
picks-cong : ∀ {i y z cur r} → (∀ j → y j ≡ z j) → Picks (cand i y) cur r → Picks (cand i z) cur r
picks-cong {i} {y} {z} y≡z p = go p
  where
  same : ∀ s → cand i y s ≡ cand i z s
  same nothing  = refl
  same (just j) = cong (heard i j) (y≡z j)

  go : ∀ {cur r} → Picks (cand i y) cur r → Picks (cand i z) cur r
  go (none empty)           = none λ s → trans (sym (same s)) (empty s)
  go (pick {s} eq least sticky) = pick (trans (sym (same s)) eq)
    (λ s' eq' → least s' (trans (same s') eq'))
    (λ s' cur≡ eq' → sticky s' cur≡ (trans (same s') eq'))

------------------------------------------------------------------------
-- A run

record Run : Set where
  field
    -- What each node holds at each time.
    x     : ℕ → Fin n → Sel
    -- Whether a node acts at a time.
    α     : ℕ → Fin n → Bool
    -- When what node i reads of node j at a time was held.
    β     : ℕ → Fin n → Fin n → ℕ
    idle  : ∀ {t i} → α (suc t) i ≡ false → x (suc t) i ≡ x t i
    acts  : ∀ {t i} → α (suc t) i ≡ true →
            Picks (cand i (λ j → x (β (suc t) i j) j)) (x t i) (x (suc t) i)
    -- Every node keeps acting.
    fair  : ∀ T i → ∃[ t ] (T ≤ t × α (suc t) i ≡ true)
    -- Every read eventually comes from after any given time.
    fresh : ∀ T → ∃[ T' ] (∀ {t i j} → T' ≤ t → T ≤ β (suc t) i j)

------------------------------------------------------------------------
-- Generic facts

private
  -- What holds at `a` and is kept by every later step holds from `a` on.
  from : ∀ (P : ℕ → Set) {a} → P a → (∀ {t} → a ≤ t → P t → P (suc t)) → ∀ {t} → a ≤ t → P t
  from P {a} base step a≤t = go (ℕ.≤⇒≤′ a≤t)
    where
    go : ∀ {t} → a ≤′ t → P t
    go ≤′-refl       = base
    go (≤′-step a≤′t) = step (ℕ.≤′⇒≤ a≤′t) (go a≤′t)

  -- What each node eventually has for good, all nodes eventually have together.
  together : ∀ {m} (P : Fin m → ℕ → Set) → (∀ i {a b} → a ≤ b → P i a → P i b) →
             (∀ i → ∃[ a ] P i a) → ∃[ T ] (∀ i → P i T)
  together {zero}  P up ev = 0 , λ ()
  together {suc m} P up ev with ev zero | together (λ i → P (suc i)) (λ i → up (suc i)) (λ i → ev (suc i))
  ... | a , pa | T , pT = a ⊔ T , λ
    { zero    → up zero (ℕ.m≤m⊔n a T) pa
    ; (suc i) → up (suc i) (ℕ.m≤n⊔m a T) (pT i)
    }

  just≢nothing : ∀ {A : Set} {a : A} → just a ≡ nothing → ⊥
  just≢nothing ()

-- A selection below height h.
Low : ℕ → Sel → Set
Low h nothing        = ⊥
Low h (just (_ , w)) = height w < h

low? : ∀ h s → Dec (Low h s)
low? h nothing        = no λ ()
low? h (just (_ , w)) = height w ℕ.<? h

private
  low-zero : ∀ s → ¬ Low 0 s
  low-zero nothing        ()
  low-zero (just (_ , w)) ()

  -- What a neighbour offers below height `suc h` it holds below height h.
  heard-low : ∀ {h i j} y {w} → heard i j y ≡ just w → height w < suc h → Low h y
  heard-low nothing        ()
  heard-low (just (_ , v)) eq w<h = ℕ.<-≤-trans (strict eq) (ℕ.≤-pred w<h)

------------------------------------------------------------------------
-- It settles

module _ (run : Run) where

  open Run run

  -- From T on, a node holding a selection below height h, or holding one then,
  -- holds what it held then.
  Settled : ℕ → ℕ → Set
  Settled h T = ∀ {t i} → T ≤ t → Low h (x t i) ⊎ Low h (x T i) → x t i ≡ x T i

  private
    settled-zero : Settled 0 0
    settled-zero {t} {i} _ (inj₁ l) = ⊥-elim (low-zero (x t i) l)
    settled-zero {t} {i} _ (inj₂ l) = ⊥-elim (low-zero (x 0 i) l)

    -- Once selections below height h hold still, those below h + 1 do.
    step : ∀ {h T} → Settled h T → ∃[ T' ] Settled (suc h) T'
    step {h} {T} settled = T' , settled'
      where
      T₁ = proj₁ (fresh T)

      -- What node i reads at the step to t + 1, and its candidates from what
      -- every node held at T.
      read : ℕ → Fin n → Fin n → Sel
      read t i j = x (β (suc t) i j) j

      now : ℕ → Fin n → Src → Maybe W
      now t i = cand i (read t i)

      held : Fin n → Src → Maybe W
      held i = cand i (λ j → x T j)

      -- From T₁ on, the candidates below height h + 1 are those held at T.
      agree→ : ∀ {t i} s {w} → T₁ ≤ t → now t i s ≡ just w → height w < suc h → held i s ≡ just w
      agree→ nothing _ eq _ = eq
      agree→ {t} {i} (just j) T₁≤t eq w<h =
        trans (cong (heard i j) (sym (settled (proj₂ (fresh T) T₁≤t) (inj₁ (heard-low (read t i j) eq w<h))))) eq

      agree← : ∀ {t i} s {w} → T₁ ≤ t → held i s ≡ just w → height w < suc h → now t i s ≡ just w
      agree← nothing _ eq _ = eq
      agree← {t} {i} (just j) T₁≤t eq w<h =
        trans (cong (heard i j) (settled (proj₂ (fresh T) T₁≤t) (inj₂ (heard-low (x T j) eq w<h)))) eq

      -- The least of node i's candidates at T, below height h + 1.
      Best : Fin n → Sel → Set
      Best i nothing        = ⊥
      Best i (just (s , w)) =
        held i s ≡ just w × height w < suc h × (∀ s' {w'} → held i s' ≡ just w' → key w ≼ key w')

      -- Node i had no candidate below height h + 1 at T.
      NoLow : Fin n → Set
      NoLow i = ∀ s {w} → held i s ≡ just w → ¬ (height w < suc h)

      -- A step from T₁ on lands on the least candidate below h + 1, or there was none.
      lands-low : ∀ {t i cur r} → T₁ ≤ t → Picks (now t i) cur r → Low (suc h) r → Best i r
      lands-low {t} {i} T₁≤t (pick {s} {w} eq least _) w<h =
        agree→ s T₁≤t eq w<h , w<h , least'
        where
        least' : ∀ s' {w'} → held i s' ≡ just w' → key w ≼ key w'
        least' s' {w'} eq' with height w' ℕ.<? suc h
        ... | yes w'<h = least s' (agree← s' T₁≤t eq' w'<h)
        ... | no  w'≮h = height-key (ℕ.<-≤-trans w<h (ℕ.≮⇒≥ w'≮h))

      lands-high : ∀ {t i cur r} → T₁ ≤ t → Picks (now t i) cur r → ¬ Low (suc h) r → NoLow i
      lands-high T₁≤t (none empty) _ s eq w<h =
        just≢nothing (trans (sym (agree← s T₁≤t eq w<h)) (empty s))
      lands-high T₁≤t (pick _ least _) high s eq w<h =
        high (ℕ.≤-<-trans (key-height (least s (agree← s T₁≤t eq w<h))) w<h)

      -- A node holding the least candidate below h + 1 keeps it.
      stays : ∀ {t i s w r} → T₁ ≤ t → Picks (now t i) (just (s , w)) r → Best i (just (s , w)) →
              r ≡ just (s , w)
      stays {s = s} T₁≤t (none empty) (eq , w<h , _) =
        ⊥-elim (just≢nothing (trans (sym (agree← s T₁≤t eq w<h)) (empty s)))
      stays {t} {i} {s} {w} T₁≤t (pick {s₀} {w₀} eq₀ least sticky) (eq , w<h , best) =
        cong just (cong₂' s≡ w≡)
        where
        eq' : now t i s ≡ just w
        eq' = agree← s T₁≤t eq w<h

        w₀≼w : key w₀ ≼ key w
        w₀≼w = least s eq'

        w₀<h : height w₀ < suc h
        w₀<h = ℕ.≤-<-trans (key-height w₀≼w) w<h

        same : key w ≡ key w₀
        same = OK.antisym (best s₀ (agree→ s₀ T₁≤t eq₀ w₀<h)) w₀≼w

        s≡ : s₀ ≡ s
        s≡ = sticky s refl eq' same

        w≡ : w₀ ≡ w
        w≡ = just-injective (trans (sym eq₀) (subst (λ s' → now t i s' ≡ just w) (sym s≡) eq'))

        cong₂' : s₀ ≡ s → w₀ ≡ w → (s₀ , w₀) ≡ (s , w)
        cong₂' refl refl = refl

      -- What becomes of node i from its first step after T₁.
      Fate : Fin n → ℕ → Set
      Fate i a = (∃[ r ] (Low (suc h) r × (∀ {t} → a ≤ t → x t i ≡ r)))
               ⊎ (∀ {t} → a ≤ t → ¬ Low (suc h) (x t i))

      fate-up : ∀ i {a b} → a ≤ b → Fate i a → Fate i b
      fate-up i a≤b (inj₁ (r , l , eq)) = inj₁ (r , l , λ b≤t → eq (ℕ.≤-trans a≤b b≤t))
      fate-up i a≤b (inj₂ high)         = inj₂ λ b≤t → high (ℕ.≤-trans a≤b b≤t)

      fate : ∀ i → ∃[ a ] Fate i a
      fate i with fair T₁ i
      ... | a , T₁≤a , on = suc a , decide (low? (suc h) (x (suc a) i))
        where
        first = acts on

        decide : Dec (Low (suc h) (x (suc a) i)) → Fate i (suc a)
        decide (yes l) = inj₁ (x (suc a) i , l , from (λ t → x t i ≡ x (suc a) i) refl keep)
          where
          best : Best i (x (suc a) i)
          best = lands-low T₁≤a first l

          keep : ∀ {t} → suc a ≤ t → x t i ≡ x (suc a) i → x (suc t) i ≡ x (suc a) i
          keep {t} a<t eq with α (suc t) i in on'
          ... | false = trans (idle on') eq
          ... | true  = go (x (suc a) i) best (subst (λ c → Picks (now t i) c (x (suc t) i)) eq (acts on'))
            where
            go : ∀ r → Best i r → Picks (now t i) r (x (suc t) i) → x (suc t) i ≡ r
            go (just (s , w)) b p = stays (ℕ.≤-trans T₁≤a (ℕ.≤-trans (ℕ.n≤1+n a) a<t)) p b
        decide (no h') = inj₂ (from (λ t → ¬ Low (suc h) (x t i)) h' keep)
          where
          none' : NoLow i
          none' = lands-high T₁≤a first h'

          keep : ∀ {t} → suc a ≤ t → ¬ Low (suc h) (x t i) → ¬ Low (suc h) (x (suc t) i)
          keep {t} a<t high with α (suc t) i in on'
          ... | false = subst (λ s → ¬ Low (suc h) s) (sym (idle on')) high
          ... | true  = λ l → go (x (suc t) i) (lands-low T₁≤t (acts on') l) l
            where
            T₁≤t = ℕ.≤-trans T₁≤a (ℕ.≤-trans (ℕ.n≤1+n a) a<t)

            go : ∀ r → Best i r → Low (suc h) r → ⊥
            go (just (s , w)) (eq , w<h , _) _ = none' s eq w<h

      T' = proj₁ (together Fate fate-up fate)

      settled' : Settled (suc h) T'
      settled' {t} {i} T'≤t low with proj₂ (together Fate fate-up fate) i
      ... | inj₁ (r , _ , eq) = trans (eq T'≤t) (sym (eq ℕ.≤-refl))
      ... | inj₂ high with low
      ...   | inj₁ l = ⊥-elim (high T'≤t l)
      ...   | inj₂ l = ⊥-elim (high ℕ.≤-refl l)

  -- For every height, selections below it eventually hold still.
  settled : ∀ h → ∃[ T ] Settled h T
  settled zero    = 0 , settled-zero
  settled (suc h) = step (proj₂ (settled h))

  -- Node i's candidates are all below height B, so after it acts it holds
  -- nothing or a route below B.
  module _ (B : ℕ)
           (own-below   : ∀ {i w} → own i ≡ just w → height w < B)
           (offer-below : ∀ {i j v w} → offer i j v ≡ just w → height w < B)
    where

    private
      Good : Sel → Set
      Good s = s ≡ nothing ⊎ Low B s

      cand-below : ∀ {i y} s {w} → cand i y s ≡ just w → height w < B
      heard-below : ∀ {i j} y {w} → heard i j y ≡ just w → height w < B
      heard-below nothing ()
      heard-below (just _) eq = offer-below eq

      cand-below nothing  eq = own-below eq
      cand-below {y = y} (just j) eq = heard-below (y j) eq

      picks-good : ∀ {c cur r} → (∀ s {w} → c s ≡ just w → height w < B) → Picks c cur r → Good r
      picks-good _     (none _)              = inj₁ refl
      picks-good below (pick {s} eq _ _) = inj₂ (below s eq)

      good-after : ∀ i → ∃[ a ] (∀ {t} → a ≤ t → Good (x t i))
      good-after i with fair 0 i
      ... | a , _ , on = suc a , from (λ t → Good (x t i)) (picks-good cand-below (acts on)) keep
        where
        keep : ∀ {t} → suc a ≤ t → Good (x t i) → Good (x (suc t) i)
        keep {t} _ g with α (suc t) i in on'
        ... | false = subst Good (sym (idle on')) g
        ... | true  = picks-good cand-below (acts on')

    -- The run reaches a state it never leaves, one the rule leaves as it is.
    settles : ∃[ T ] ((∀ {t} → T ≤ t → ∀ i → x t i ≡ x T i) × Stable (x T))
    settles = T , still , stable
      where
      T₀ = proj₁ (settled B)
      sB = proj₂ (settled B)

      G = together (λ i a → ∀ {t} → a ≤ t → Good (x t i))
                   (λ i a≤b g b≤t → g (ℕ.≤-trans a≤b b≤t)) good-after
      T = T₀ ⊔ proj₁ G

      T₀≤ : ∀ {t} → T ≤ t → T₀ ≤ t
      T₀≤ T≤t = ℕ.≤-trans (ℕ.m≤m⊔n T₀ (proj₁ G)) T≤t

      good : ∀ {t} i → T ≤ t → Good (x t i)
      good i T≤t = proj₂ G i (ℕ.≤-trans (ℕ.m≤n⊔m T₀ (proj₁ G)) T≤t)

      final : ∀ {i} → Dec (Low B (x T₀ i)) → Sel
      final {i} (yes _) = x T₀ i
      final     (no  _) = nothing

      -- From T on, a node holds what it held at T₀ if that was below B, and
      -- nothing otherwise.
      fixed : ∀ {t} i → T ≤ t → x t i ≡ final (low? B (x T₀ i))
      fixed {t} i T≤t with low? B (x T₀ i) | good i T≤t
      ... | yes l  | _          = sB (T₀≤ T≤t) (inj₂ l)
      ... | no  nl | inj₁ none' = none'
      ... | no  nl | inj₂ l     = ⊥-elim (nl (subst (Low B) (sB (T₀≤ T≤t) (inj₁ l)) l))

      still : ∀ {t} → T ≤ t → ∀ i → x t i ≡ x T i
      still T≤t i = trans (fixed i T≤t) (sym (fixed i ℕ.≤-refl))

      -- Each node acts again once its reads come from after T.
      stable : Stable (x T)
      stable i with fresh T
      ... | T₃ , fr with fair (T ⊔ T₃) i
      ...   | t , le , on =
        subst₂' (still (ℕ.≤-trans (ℕ.m≤m⊔n T T₃) le) i) (still (ℕ.≤-trans (ℕ.m≤m⊔n T T₃) (ℕ.≤-trans le (ℕ.n≤1+n t))) i)
          (picks-cong (λ j → still (fr (ℕ.≤-trans (ℕ.m≤n⊔m T T₃) le)) j) (acts on))
        where
        subst₂' : ∀ {c a b} → a ≡ x T i → b ≡ x T i → Picks c a b → Picks c (x T i) (x T i)
        subst₂' refl refl p = p

------------------------------------------------------------------------
-- Every state it settles in holds the same rank and mark

-- The key a node holds, if any.
keyOf : Sel → Maybe K
keyOf nothing        = nothing
keyOf (just (_ , w)) = just (key w)

private
  heard-from : ∀ {i j} y {w} → heard i j y ≡ just w → ∃[ s ] ∃[ v ] (y ≡ just (s , v) × offer i j v ≡ just w)
  heard-from nothing        ()
  heard-from (just (s , v)) eq = s , v , refl , eq

  -- A selection's height, 0 for none.
  heightOf : Sel → ℕ
  heightOf nothing        = 0
  heightOf (just (_ , w)) = height w

  low-or-none : ∀ s → s ≡ nothing ⊎ Low (suc (heightOf s)) s
  low-or-none nothing        = inj₁ refl
  low-or-none (just (_ , w)) = inj₂ ℕ.≤-refl

  same-height : ∀ {v w} → key v ≡ key w → height v ≡ height w
  same-height eq = ℕ.≤-antisym (key-height (OK.reflexive eq)) (key-height (OK.reflexive (sym eq)))

-- What a node may assume of what a neighbour holds, if anything.
FitsSel : (Fin n → Fin n → W → Set) → Fin n → Fin n → Sel → Set
FitsSel Fits i j nothing        = ⊤
FitsSel Fits i j (just (_ , v)) = Fits i j v

module _
  -- Whether a route's path names a node: a route node i takes from j names i,
  -- j, and what the route it extends names.
  (Through : Fin n → W → Set)
  (own-through   : ∀ {i k w} → own i ≡ just w → Through k w → k ≡ i)
  (offer-through : ∀ {i j k v w} → offer i j v ≡ just w → Through k w → k ≡ i ⊎ k ≡ j ⊎ Through k v)
  -- What node i may assume of a route neighbour j holds where it settles.
  (Fits : Fin n → Fin n → W → Set)
  -- Node i takes a route by its key alone, but for refusing one that names i.
  (offer-key : ∀ {i j v v' w} → Fits i j v → Fits i j v' → key v ≡ key v' → offer i j v ≡ just w →
               Through i v' ⊎ ∃[ w' ] (offer i j v' ≡ just w' × key w ≡ key w'))
  where

  private
    -- In an optimal state, a node a held route names holds a route no higher.
    through : ∀ {z} → Optimal z → ∀ fuel {i j s v} → height v < fuel → z j ≡ just (s , v) → Through i v →
              ∃[ s' ] ∃[ u ] (z i ≡ just (s' , u) × height u ≤ height v)
    through {z} opt (suc fuel) {i} {j} {s} {v} v<f zj th = go s (proj₁ (subst (Least (cand j z)) zj (opt j)))
      where
      here : i ≡ j → ∃[ s' ] ∃[ u ] (z i ≡ just (s' , u) × height u ≤ height v)
      here refl = s , v , zj , ℕ.≤-refl

      go : ∀ s → cand j z s ≡ just v → ∃[ s' ] ∃[ u ] (z i ≡ just (s' , u) × height u ≤ height v)
      go nothing  eq = here (own-through eq th)
      go (just k) eq with heard-from (z k) eq
      ... | s₁ , u , zk , off with offer-through off th
      ...   | inj₁ i≡j = here i≡j
      ...   | inj₂ (inj₁ refl) = s₁ , u , zk , ℕ.<⇒≤ (strict off)
      ...   | inj₂ (inj₂ th') with through opt fuel (ℕ.<-≤-trans (strict off) (ℕ.≤-pred v<f)) zk th'
      ...     | s' , u' , zi , u'≤u = s' , u' , zi , ℕ.≤-trans u'≤u (ℕ.<⇒≤ (strict off))

    -- Node i in z holds a key no greater than any of its candidates.
    least-of : ∀ {z} → Optimal z → ∀ i s {w} → cand i z s ≡ just w →
               ∃[ s' ] ∃[ w' ] (z i ≡ just (s' , w') × key w' ≼ key w)
    least-of {z} opt i s eq with z i | opt i
    ... | nothing         | empty      = ⊥-elim (just≢nothing (trans (sym eq) (empty s)))
    ... | just (s' , w')  | (_ , least) = s' , w' , refl , least s eq

    -- Where y holds a route below height h + 1, z holds one of no greater key,
    -- given the two agree below h.
    side : ∀ {y z} → Optimal y → Optimal z → (∀ i j → FitsSel Fits i j (y j)) → (∀ i j → FitsSel Fits i j (z j)) →
           ∀ {h} → (∀ i → Low h (y i) ⊎ Low h (z i) → keyOf (y i) ≡ keyOf (z i)) →
           ∀ {i s w} → y i ≡ just (s , w) → height w < suc h →
           ∃[ s' ] ∃[ w' ] (z i ≡ just (s' , w') × key w' ≼ key w)
    side {y} {z} opt-y opt-z fit-y fit-z {h} agree {i} {s} {w} yi w<h =
      go s (proj₁ (subst (Least (cand i y)) yi (opt-y i)))
      where
      go : ∀ s → cand i y s ≡ just w → ∃[ s' ] ∃[ w' ] (z i ≡ just (s' , w') × key w' ≼ key w)
      go nothing  eq = least-of opt-z i nothing eq
      go (just j) eq with heard-from (y j) eq
      ... | s₁ , v , yj , off = from-z (z j) refl
        where
        v<h : height v < h
        v<h = ℕ.<-≤-trans (strict off) (ℕ.≤-pred w<h)

        keys : keyOf (y j) ≡ keyOf (z j)
        keys = agree j (inj₁ (subst (Low h) (sym yj) v<h))

        from-z : ∀ zj → z j ≡ zj → ∃[ s' ] ∃[ w' ] (z i ≡ just (s' , w') × key w' ≼ key w)
        from-z nothing        zj≡ with trans (trans (sym (cong keyOf yj)) keys) (cong keyOf zj≡)
        ... | ()
        from-z (just (s₂ , v')) zj≡ with offer-key (subst (FitsSel Fits i j) yj (fit-y i j))
                                                  (subst (FitsSel Fits i j) zj≡ (fit-z i j))
                                                  kv off
          where
          kv : key v ≡ key v'
          kv = just-injective (trans (trans (sym (cong keyOf yj)) keys) (cong keyOf zj≡))
        ... | inj₂ (w'' , off' , kw) with least-of opt-z i (just j) (trans (cong (heard i j) zj≡) off')
        ...   | s' , w' , zi , le = s' , w' , zi , subst (key w' ≼_) (sym kw) le
        from-z (just (s₂ , v')) zj≡ | inj₁ th with through opt-z (suc (height v')) ℕ.≤-refl zj≡ th
        ... | s' , u , zi , u≤v' = s' , u , zi , height-key (ℕ.≤-<-trans u≤v'
              (subst (_< height w) (same-height (just-injective
                (trans (trans (sym (cong keyOf yj)) keys) (cong keyOf zj≡)))) (strict off)))

    one : ∀ {y z} → Optimal y → Optimal z → (∀ i j → FitsSel Fits i j (y j)) → (∀ i j → FitsSel Fits i j (z j)) →
          ∀ {h} → (∀ i → Low h (y i) ⊎ Low h (z i) → keyOf (y i) ≡ keyOf (z i)) →
          ∀ i → Low (suc h) (y i) → keyOf (y i) ≡ keyOf (z i)
    one {y} {z} opt-y opt-z fit-y fit-z {h} agree i l with y i in yi
    ... | just (s , w) with side opt-y opt-z fit-y fit-z agree yi l
    ...   | s' , w' , zi , w'≼w with side opt-z opt-y fit-z fit-y (λ k p → sym (agree k (swap p))) zi
                                     (ℕ.≤-<-trans (key-height w'≼w) l)
    ...     | s'' , w'' , yi' , w''≼w' with trans (sym yi') yi
    ...       | refl = trans (cong just (OK.antisym w''≼w' w'≼w)) (sym (cong keyOf zi))

    agree-all : ∀ {y z} → Optimal y → Optimal z → (∀ i j → FitsSel Fits i j (y j)) → (∀ i j → FitsSel Fits i j (z j)) →
                ∀ h i → Low h (y i) ⊎ Low h (z i) → keyOf (y i) ≡ keyOf (z i)
    agree-all {y} {z} _ _ _ _ zero i (inj₁ l) = ⊥-elim (low-zero (y i) l)
    agree-all {y} {z} _ _ _ _ zero i (inj₂ l) = ⊥-elim (low-zero (z i) l)
    agree-all opt-y opt-z fit-y fit-z (suc h) i (inj₁ l) =
      one opt-y opt-z fit-y fit-z (agree-all opt-y opt-z fit-y fit-z h) i l
    agree-all opt-y opt-z fit-y fit-z (suc h) i (inj₂ l) =
      sym (one opt-z opt-y fit-z fit-y (λ k p → sym (agree-all opt-y opt-z fit-y fit-z h k (swap p))) i l)

  -- Any two optimal states, such as a state the sticky rule settles in and the
  -- fixed order's fixed point, hold the same key at every node.
  same-keys : ∀ {y z} → Optimal y → Optimal z → (∀ i j → FitsSel Fits i j (y j)) → (∀ i j → FitsSel Fits i j (z j)) →
              ∀ i → keyOf (y i) ≡ keyOf (z i)
  same-keys {y} {z} opt-y opt-z fit-y fit-z i with low-or-none (y i) | low-or-none (z i)
  ... | inj₂ l  | _      = agree-all opt-y opt-z fit-y fit-z _ i (inj₁ l)
  ... | inj₁ _  | inj₂ l = agree-all opt-y opt-z fit-y fit-z _ i (inj₂ l)
  ... | inj₁ yn | inj₁ zn = trans (cong keyOf yn) (sym (cong keyOf zn))
