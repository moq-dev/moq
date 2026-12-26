--------------------------------------------------------------------------------
-- The rule as it runs (`Sticky`), for routes between forwarding nodes (`Route`).
--
-- A route here is one Rust can hold: its penalty is 127 minus an `i8` priority,
-- so at most 255, and its cost a `u64`, so at most the metric. Its rank and mark
-- are what `order` compares before the next hop in use: draining, penalty, cost,
-- then the mark. The height packs draining, penalty, and cost into one number,
-- in the same order, so a lower rank and mark is never higher. Every link that is
-- up costs at least 1, as `Router::connect` refuses a free port, so every hop
-- raises the height. A node's own route, and its marked identity's, is whatever
-- the caller gives it: Rust offers that route itself (`Offer::own`), so the free
-- link to the marked identity is no hop here.
--------------------------------------------------------------------------------

open import Data.Nat.Base using (ℕ)

module StickyRoute (relay mark : ℕ → ℕ) where

open import Data.Bool.Base using (Bool; true; false; _∨_; _∧_; not; T)
import Data.Bool.Base as Boolᵇ
open import Data.Empty using (⊥-elim)
open import Data.Fin.Base using (Fin; toℕ)
open import Data.List.Base using (List; []; _∷_; null; length; any; zip)
open import Data.List.Relation.Unary.Any using (here; there)
open import Data.Fin.Properties using (toℕ-injective)
open import Data.Maybe.Base using (Maybe; nothing; just)
open import Data.Nat.Base using (suc; _≤_; _<_; _+_; _*_; _⊔_; _<ᵇ_; _≤ᵇ_; z≤n; s≤s)
import Data.Nat.Properties as ℕ
open import Data.Product.Base using (Σ; _×_; _,_; proj₁; proj₂; ∃-syntax)
open import Data.Sum.Base using (_⊎_; inj₁; inj₂)
open import Relation.Binary.PropositionalEquality using (_≡_; _≢_; refl; sym; trans; cong; subst)
open import Relation.Nullary.Decidable.Core using (Dec; yes; no)
open import Relation.Nullary.Negation.Core using (¬_; contradiction)

open import RoutingLib.Routing.Basics.Path.Uncertified using (Path; Edge; _⇿_; _∈ₚ_; _∈ₑ_; left; right)
open import RoutingLib.Routing.Basics.Path.Uncertified.Properties using (_⇿?_; _∈ₚ?_)

open import Order
open import Route relay mark

private
  module L = Link

------------------------------------------------------------------------
-- Routes Rust can hold, their rank and mark, and a height under them

Bounded : Valid → Set
Bounded v = penalty v ≤ 255 × cost v ≤ metric

W : Set
W = Σ Valid Bounded

K : Set
K = Bool × ℕ × ℕ × Bool

OK : Ordered K
OK = lex bool (lex nat (lex nat bool))

rank-mark : Valid → K
rank-mark v = draining v , penalty v , cost v , marked v

key : W → K
key (v , _) = rank-mark v

-- One more than the highest cost, opaque so that Agda never unfolds the literal.
abstract
  M : ℕ
  M = suc metric

  metric<M : metric < M
  metric<M = ℕ.≤-refl

drain-height : Bool → ℕ
drain-height false = 0
drain-height true  = 256 * M

pack : Bool → ℕ → ℕ → ℕ
pack d p c = drain-height d + (p * M + c)

height : W → ℕ
height (v , _) = pack (draining v) (penalty v) (cost v)

-- Above every height.
B : ℕ
B = 256 * M + 256 * M

private
  low-part : ∀ {p c} → p ≤ 255 → c ≤ metric → p * M + c < 256 * M
  low-part p≤ c≤ = ℕ.<-≤-trans (ℕ.+-mono-≤-< (ℕ.*-monoˡ-≤ M p≤) (ℕ.≤-<-trans c≤ metric<M))
                                (ℕ.≤-reflexive (ℕ.+-comm (255 * M) M))

  drain-below : ∀ d → drain-height d ≤ 256 * M
  drain-below false = z≤n
  drain-below true  = ℕ.≤-refl

height-below : ∀ w → height w < B
height-below (v , pb , cb) =
  ℕ.+-mono-≤-< (drain-below (draining v)) (low-part pb cb)

key-height : ∀ {v w} → Ordered._≤_ OK (key v) (key w) → height v ≤ height w
key-height {route _ false p c _ _ _ , pb , cb} {route _ true _ _ _ _ _ , _} (inj₁ _) =
  ℕ.≤-trans (ℕ.<⇒≤ (low-part pb cb)) (ℕ.m≤m+n (256 * M) _)
key-height {route _ d _ _ _ _ _ , _} {route _ .d _ _ _ _ _ , _} (inj₁ (Boolᵇ.b≤b , d≢d)) = contradiction refl d≢d
key-height {route _ d p c _ _ _ , _ , cb} {route _ .d p' c' _ _ _ , _} (inj₂ (refl , inj₁ (p≤p' , p≢p'))) =
  ℕ.+-monoʳ-≤ (drain-height d)
    (ℕ.≤-trans (ℕ.<⇒≤ (ℕ.+-mono-≤-< (ℕ.≤-refl {p * M}) (ℕ.≤-<-trans cb metric<M)))
    (ℕ.≤-trans (ℕ.≤-reflexive (ℕ.+-comm (p * M) M))
    (ℕ.≤-trans (ℕ.*-monoˡ-≤ M (ℕ.≤∧≢⇒< p≤p' p≢p'))
               (ℕ.m≤m+n (p' * M) c'))))
key-height {route _ d p c _ _ _ , _} {route _ .d .p c' _ _ _ , _} (inj₂ (refl , inj₂ (refl , inj₁ (c≤c' , _)))) =
  ℕ.+-monoʳ-≤ (drain-height d) (ℕ.+-monoʳ-≤ (p * M) c≤c')
key-height {route _ d p c _ _ _ , _} {route _ .d .p .c _ _ _ , _} (inj₂ (refl , inj₂ (refl , inj₂ (refl , _)))) =
  ℕ.≤-refl

-- The fixed order (`OV`) leads with the rank and mark.
ordered-key : ∀ {v w} → Ordered._≤_ OV v w → Ordered._≤_ OK (rank-mark v) (rank-mark w)
ordered-key (inj₁ (_ , tt≢tt)) = contradiction refl tt≢tt
ordered-key (inj₂ (_ , inj₁ d<)) = inj₁ d<
ordered-key (inj₂ (_ , inj₂ (d≡ , inj₁ p<))) = inj₂ (d≡ , inj₁ p<)
ordered-key (inj₂ (_ , inj₂ (d≡ , inj₂ (p≡ , inj₁ c<)))) = inj₂ (d≡ , inj₂ (p≡ , inj₁ c<))
ordered-key (inj₂ (_ , inj₂ (d≡ , inj₂ (p≡ , inj₂ (c≡ , inj₁ (m≤ , _)))))) =
  inj₂ (d≡ , inj₂ (p≡ , inj₂ (c≡ , m≤)))
ordered-key (inj₂ (_ , inj₂ (d≡ , inj₂ (p≡ , inj₂ (c≡ , inj₂ (refl , _)))))) =
  inj₂ (d≡ , inj₂ (p≡ , inj₂ (c≡ , Boolᵇ.b≤b)))

------------------------------------------------------------------------
-- What `extend` does to a route it takes

private
  valid-injective : ∀ {v w} → valid v ≡ valid w → v ≡ w
  valid-injective refl = refl

  ∨-false : ∀ a {b} → a ∨ b ≡ false → a ≡ false × b ≡ false
  ∨-false false eq = refl , eq
  ∨-false true  ()

  not-false : ∀ b → not b ≡ false → b ≡ true
  not-false true  _  = refl
  not-false false ()

  <ᵇ-false : ∀ m n → (m <ᵇ n) ≡ false → n ≤ m
  <ᵇ-false m n eq with m ℕ.<? n
  ... | yes m<n = ⊥-elim (subst T eq (ℕ.<⇒<ᵇ m<n))
  ... | no  m≮n = ℕ.≮⇒≥ m≮n

-- What crossing a link from j to i makes of route v.
crossed : Link → ℕ → ℕ → Valid → Valid
crossed f i j v = route (lead v)
  (draining v ∨ L.drains f ∨ marks f (i , j) (path v))
  (L.penalty f ⊔ penalty v)
  (L.cost f + cost v)
  (marked v ∨ L.marked-here f)
  ((i , j) ∷ path v)
  (L.session f ∷ extra v)

accepts : ∀ f i j v w → extend f (i , j) (valid v) ≡ valid w →
          (i , j) ⇿ path v × ¬ (i ∈ₚ path v) × refuses f (i , j) v ≡ false × w ≡ crossed f i j v
accepts f i j v w with (i , j) ⇿? path v | i ∈ₚ? path v
... | no  _  | _     = λ ()
... | yes _  | yes _ = λ ()
... | yes ij | no i∉ with refuses f (i , j) v
...   | true  = λ ()
...   | false = λ eq → ij , i∉ , refl , sym (valid-injective eq)

-- A link that takes a route is up and keeps its cost within the metric.
taken : ∀ f e v → refuses f e v ≡ false → L.up f ≡ true × L.cost f + cost v ≤ metric
taken f e v r with ∨-false (not (L.up f)) r
... | nu , r₁ with ∨-false (Data.List.Base.null (path v) ∧ not (L.claimed f)) r₁
... | _ , r₂ with ∨-false (marked v ∧ L.marked-there f) r₂
... | _ , r₃ with ∨-false (max-hops ≤ᵇ suc (length (path v))) r₃
... | _ , r₄ with ∨-false (metric <ᵇ L.cost f + cost v) r₄
... | met , _ = not-false (L.up f) nu , <ᵇ-false metric _ met

-- A route a link takes.
extend-takes : ∀ f i j v → (i , j) ⇿ path v → ¬ (i ∈ₚ path v) → refuses f (i , j) v ≡ false →
               extend f (i , j) (valid v) ≡ valid (crossed f i j v)
extend-takes f i j v ij i∉ r with (i , j) ⇿? path v | i ∈ₚ? path v
... | no ¬ij | _      = contradiction ij ¬ij
... | yes _  | yes i∈ = contradiction i∈ i∉
... | yes _  | no _ rewrite r = refl

-- A link refuses a route by its filters, each false.
refuses-from : ∀ f e v → L.up f ≡ true → (null (path v) ∧ not (L.claimed f)) ≡ false →
               (marked v ∧ L.marked-there f) ≡ false → (max-hops ≤ᵇ suc (length (path v))) ≡ false →
               (metric <ᵇ L.cost f + cost v) ≡ false → any (closed (L.floors f)) (zip (path v) (extra v)) ≡ false →
               refuses f e v ≡ false
refuses-from f e v up c m h mt fl rewrite up | c | m | h | mt | fl = refl

-- The parts of a refusal `Fits` leaves to the route's rank and mark.
refused-by-key : ∀ f e v → refuses f e v ≡ false →
                 (marked v ∧ L.marked-there f) ≡ false × (metric <ᵇ L.cost f + cost v) ≡ false
refused-by-key f e v r with ∨-false (not (L.up f)) r
... | _ , r₁ with ∨-false (null (path v) ∧ not (L.claimed f)) r₁
... | _ , r₂ with ∨-false (marked v ∧ L.marked-there f) r₂
... | m , r₃ with ∨-false (max-hops ≤ᵇ suc (length (path v))) r₃
... | _ , r₄ with ∨-false (metric <ᵇ L.cost f + cost v) r₄
... | met , _ = m , met

private
  ends : ∀ {k a b} → k ∈ₑ (a , b) → k ≡ a ⊎ k ≡ b
  ends left  = inj₁ refl
  ends right = inj₂ refl

  -- A named drain adds nothing to a route already draining or crossing GOAWAY.
  absorb : ∀ a b c → (c ≡ true → a ∨ b ≡ true) → a ∨ b ∨ c ≡ a ∨ b
  absorb true  _     _     _ = refl
  absorb false true  _     _ = refl
  absorb false false false _ = refl
  absorb false false true  k with k refl
  ... | ()

------------------------------------------------------------------------
-- A network

module Network {n : ℕ} (A : Fin n → Fin n → Link)
  -- A priority is an `i8`.
  (link-penalty : ∀ i j → L.penalty (A i j) ≤ 255)
  -- `Router::connect` refuses a free port.
  (link-cost : ∀ i j → L.up (A i j) ≡ true → 1 ≤ L.cost (A i j))
  where

  private
    bounded : ∀ i j v → Bounded v → ∀ w → extend (A i j) (toℕ i , toℕ j) (valid v) ≡ valid w → Bounded w
    bounded i j v (pb , _) w eq with accepts (A i j) (toℕ i) (toℕ j) v w eq
    ... | _ , _ , r , w≡ =
      subst Bounded (sym w≡) (ℕ.⊔-lub (link-penalty i j) pb , proj₂ (taken (A i j) (toℕ i , toℕ j) v r))

    lift : ∀ i j v → Bounded v → ∀ r → extend (A i j) (toℕ i , toℕ j) (valid v) ≡ r → Maybe W
    lift i j v b invalid   _  = nothing
    lift i j v b (valid w) eq = just (w , bounded i j v b w eq)

  -- What node i takes from neighbour j holding v.
  offer : Fin n → Fin n → W → Maybe W
  offer i j (v , b) = lift i j v b (extend (A i j) (toℕ i , toℕ j) (valid v)) refl

  private
    drain-mono : ∀ d x → drain-height d ≤ drain-height (d ∨ x)
    drain-mono false _ = z≤n
    drain-mono true  _ = ℕ.≤-refl

    lift-strict : ∀ i j v b r eq {w} → lift i j v b r eq ≡ just w → height (v , b) < height w
    lift-strict i j v b invalid   eq ()
    lift-strict i j v b (valid w) eq refl with accepts (A i j) (toℕ i) (toℕ j) v w eq
    ... | _ , _ , r , w≡ =
      subst (λ u → height (v , b) < pack (draining u) (penalty u) (cost u)) (sym w≡)
        (ℕ.+-mono-≤-< (drain-mono (draining v) _)
          (ℕ.+-mono-≤-< (ℕ.*-monoˡ-≤ M (ℕ.m≤n⊔m (L.penalty (A i j)) (penalty v)))
                        (ℕ.+-monoˡ-≤ (cost v) (link-cost i j (proj₁ (taken (A i j) (toℕ i , toℕ j) v r))))))

  -- Every hop raises the height.
  strict : ∀ {i j v w} → offer i j v ≡ just w → height v < height w
  strict {i} {j} {v , b} = lift-strict i j v b _ refl

  private
    lift-shape : ∀ i j v b r eq {w} → lift i j v b r eq ≡ just w →
                 refuses (A i j) (toℕ i , toℕ j) v ≡ false × proj₁ w ≡ crossed (A i j) (toℕ i) (toℕ j) v
    lift-shape i j v b invalid   eq ()
    lift-shape i j v b (valid w) eq refl with accepts (A i j) (toℕ i) (toℕ j) v w eq
    ... | _ , _ , r , w≡ = r , w≡

    offer-shape : ∀ {i j v b w} → offer i j (v , b) ≡ just w →
                  refuses (A i j) (toℕ i , toℕ j) v ≡ false × proj₁ w ≡ crossed (A i j) (toℕ i) (toℕ j) v
    offer-shape {i} {j} {v} {b} = lift-shape i j v b _ refl

    offer-takes : ∀ i j v b w → extend (A i j) (toℕ i , toℕ j) (valid v) ≡ valid w →
                  ∃[ bw ] (offer i j (v , b) ≡ just (w , bw))
    offer-takes i j v b w = go _ refl
      where
      go : ∀ r (e : extend (A i j) (toℕ i , toℕ j) (valid v) ≡ r) → r ≡ valid w →
           ∃[ bw ] (lift i j v b r e ≡ just (w , bw))
      go .(valid w) e refl = bounded i j v b w e , refl

  -- Whether a route's path names node k.
  Through : Fin n → W → Set
  Through k (v , _) = toℕ k ∈ₚ path v

  offer-through : ∀ {i j k v w} → offer i j v ≡ just w → Through k w → k ≡ i ⊎ k ≡ j ⊎ Through k v
  offer-through {i} {j} {k} {v , b} {w , _} eq th =
    named (subst (λ u → toℕ k ∈ₚ path u) (proj₂ (offer-shape {i} {j} {v} {b} eq)) th)
    where
    edge : toℕ k ≡ toℕ i ⊎ toℕ k ≡ toℕ j → k ≡ i ⊎ k ≡ j ⊎ Through k (v , b)
    edge (inj₁ k≡i) = inj₁ (toℕ-injective k≡i)
    edge (inj₂ k≡j) = inj₂ (inj₁ (toℕ-injective k≡j))

    named : toℕ k ∈ₚ ((toℕ i , toℕ j) ∷ path v) → k ≡ i ⊎ k ≡ j ⊎ Through k (v , b)
    named (here e)    = edge (ends e)
    named (there th') = inj₂ (inj₂ th')

  -- What node i may assume of the route neighbour j holds where it settles, when
  -- their link is up: it starts at j, it is short of the hop limit, and no filter
  -- that reads its path refuses it: no floor covers it, it is not j's own route
  -- with no claim behind it, and it names no node known draining unless it is
  -- draining already or j sent GOAWAY. The router knows no node draining.
  Fits : Fin n → Fin n → W → Set
  Fits i j (v , _) = L.up f ≡ true →
      (toℕ i , toℕ j) ⇿ path v
    × (max-hops ≤ᵇ suc (length (path v))) ≡ false
    × any (closed (L.floors f)) (zip (path v) (extra v)) ≡ false
    × (null (path v) ∧ not (L.claimed f)) ≡ false
    × (marks f (toℕ i , toℕ j) (path v) ≡ true → draining v ∨ L.drains f ≡ true)
    where f = A i j

  -- Node i takes a route that fits by its rank and mark alone, but for refusing
  -- one that names i.
  offer-key : ∀ {i j v v' w} → Fits i j v → Fits i j v' → key v ≡ key v' → offer i j v ≡ just w →
              Through i v' ⊎ ∃[ w' ] (offer i j v' ≡ just w' × key w ≡ key w')
  offer-key {i} {j} {route l d p c m pa ex , b} {route l' .d .p .c .m pa' ex' , b'} {w , bw} fit fit' refl eq =
    decide (toℕ i ∈ₚ? pa')
    where
    f = A i j
    v  = route l d p c m pa ex
    r  = proj₁ (offer-shape {i} {j} {v} {b} eq)
    w≡ = proj₂ (offer-shape {i} {j} {v} {b} eq)
    v' = route l' d p c m pa' ex'
    e = (toℕ i , toℕ j)
    up = proj₁ (taken f e v r)
    F  = fit up
    F' = fit' up
    by-key = refused-by-key f e v r

    Goal = Through i (v' , b') ⊎ ∃[ w' ] (offer i j (v' , b') ≡ just w' × key (w , bw) ≡ key w')

    decide : Dec (toℕ i ∈ₚ pa') → Goal
    decide (yes i∈) = inj₁ i∈
    decide (no  i∉) = inj₂ (_ , proj₂ taken' , trans (cong rank-mark w≡) keys)
      where
      taken' = offer-takes i j v' b' (crossed f (toℕ i) (toℕ j) v')
        (extend-takes f (toℕ i) (toℕ j) v' (proj₁ F') i∉
          (refuses-from f e v' up (proj₁ (proj₂ (proj₂ (proj₂ F')))) (proj₁ by-key)
            (proj₁ (proj₂ F')) (proj₂ by-key) (proj₁ (proj₂ (proj₂ F')))))

      keys : rank-mark (crossed f (toℕ i) (toℕ j) v) ≡ rank-mark (crossed f (toℕ i) (toℕ j) v')
      keys = cong (λ x → x , L.penalty f ⊔ p , L.cost f + c , m ∨ L.marked-here f)
        (trans (absorb d (L.drains f) (marks f e pa) (proj₂ (proj₂ (proj₂ (proj₂ F)))))
          (sym (absorb d (L.drains f) (marks f e pa') (proj₂ (proj₂ (proj₂ (proj₂ F')))))))

  -- The sticky rule on this network, each node given its own route, if any.
  module Sticky-rule (own : Fin n → Maybe W) where

    open import Sticky n OK key height (λ {v} {w} → key-height {v} {w}) own offer (λ {i} {j} {v} {w} → strict {i} {j} {v} {w}) public

    -- Every run settles in a state the rule leaves as it is.
    route-settles : (run : Run) →
                    ∃[ T ] ((∀ {t} → T ≤ t → ∀ i → Run.x run t i ≡ Run.x run T i) × Stable (Run.x run T))
    route-settles run = settles run B (λ {_} {w} _ → height-below w) (λ {_} {_} {_} {w} _ → height-below w)

    -- Holding a candidate least by the fixed order, or nothing with none.
    FixedLeast : (Src → Maybe W) → Sel → Set
    FixedLeast c nothing        = ∀ s → c s ≡ nothing
    FixedLeast c (just (s , w)) =
      c s ≡ just w × (∀ s' {w'} → c s' ≡ just w' → Ordered._≤_ OV (proj₁ w) (proj₁ w'))

    -- The fixed order's fixed point, every node holding the candidate least by
    -- it, is optimal.
    fixed-optimal : ∀ {y} → (∀ i → FixedLeast (cand i y) (y i)) → Optimal y
    fixed-optimal {y} fixed i = go (y i) (fixed i)
      where
      go : ∀ r → FixedLeast (cand i y) r → Least (cand i y) r
      go nothing        empty        = empty
      go (just (s , w)) (eq , least) = eq , λ s' {w'} eq' → ordered-key {proj₁ w} {proj₁ w'} (least s' eq')

    -- Given own routes that name no node but their own, any two optimal states
    -- whose routes fit, such as one the sticky rule settles in and the fixed
    -- order's fixed point, hold the same rank and mark at every node.
    route-same-keys : (∀ {i k w} → own i ≡ just w → Through k w → k ≡ i) →
                      ∀ {y z} → Optimal y → Optimal z →
                      (∀ i j → FitsSel Fits i j (y j)) → (∀ i j → FitsSel Fits i j (z j)) →
                      ∀ i → keyOf (y i) ≡ keyOf (z i)
    route-same-keys own-through = same-keys Through own-through offer-through Fits offer-key
