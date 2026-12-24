//! Keeping a fetched or re-read fragment inline: what it costs, what it
//! saves, and what ships either way.

use super::super::pricing::{
    KEEP_INLINE_MAX_FORFEIT, billed_tokens, fetches_to_repay_a_break,
    keeping_it_inline_is_worth_it, tokens_a_rewrite_rereads,
};
use super::super::{Message, MessageContent};
use super::{Pass, Work, compress_preserving_code, count_tokens};
use crate::options::EngineOptions;
use crate::refs::{RefCollector, RefId};
use crate::types::Kind;

/// How badly the fragments a message would re-elide are wanted.
struct Demand {
    /// Every such fragment, with its tokens.
    here: Vec<(RefId, u32)>,
    /// The ones an earlier turn, or this message, already settled inline.
    pinned: Vec<RefId>,
    /// Tokens a promotion protects.
    protected: u32,
    fetches: u32,
}

/// What a rewrite at this message makes the provider read again.
struct Rewrite {
    break_cost: u32,
    beyond_lookback: bool,
    whole: u32,
    repaid: bool,
}

/// A representation of the message that has not been shipped yet.
struct Candidate {
    content: MessageContent,
    kinds: Vec<Kind>,
    refs: RefCollector,
}

/// What the best representation on offer gives up against what ships now.
struct Growth {
    forfeited: u32,
    /// Whether it is a partial one rather than the whole original.
    selective: bool,
}

impl Pass<'_> {
    /// Weigh undoing this message's compression, whole or in part, against
    /// eliding again what the model has already asked for.
    pub(super) fn keep_inline_if_worth_it(
        &mut self,
        index: usize,
        messages: &mut [Message],
        opts_here: &EngineOptions,
        work: &mut Work,
    ) {
        let Some(original) = work.before_compression.take() else {
            return;
        };
        let demand = self.weigh_demand(work);
        if !work.compressed_here || demand.protected == 0 {
            return;
        }
        let Demand {
            protected, fetches, ..
        } = demand;
        let demanded: Vec<RefId> = demand.here.iter().map(|(id, _)| *id).collect();
        let keep_all: Vec<RefId> = self
            .req
            .keep_inline
            .iter()
            .chain(work.read_again.iter())
            .copied()
            .collect();
        if demanded.iter().all(|id| work.read_again.contains(id)) {
            work.kept_reason = "read_again";
        }
        let rewrite = self.price_rewrite(index, messages, &demand);
        // Price the representation we would actually ship. A single
        // fetched function must not be charged for restoring every
        // unrelated body in a large source file.
        let selective = rewrite
            .repaid
            .then(|| {
                // The options this message was compressed under: a
                // matured read with one body fetched back keeps the
                // rest of its bodies elided.
                self.candidate(&original, &work.role, opts_here, &keep_all)
            })
            .flatten();
        let recovery_content = selective.as_ref().map_or(&original, |each| &each.content);
        // What this message shipped last turn when some of its
        // fragments are already pinned: those whole, the rest elided.
        // It is both the baseline a promotion gives compression up
        // against and what a refusal ships, because re-eliding the
        // pinned ones would be a second rewrite, not the absence of one.
        let mixed = !demand.pinned.is_empty() && demand.pinned.len() < demand.here.len();
        let pinned_shape = if mixed {
            self.candidate(&original, &work.role, opts_here, &demand.pinned)
        } else {
            None
        };
        let baseline = if mixed {
            pinned_shape
                .as_ref()
                .map_or(&original, |each| &each.content)
        } else {
            &messages[index].content
        };
        let forfeited = count_tokens(recovery_content, &work.role)
            .saturating_sub(count_tokens(baseline, &work.role));
        let growth = Growth {
            forfeited,
            selective: selective.is_some(),
        };
        if keeping_it_inline_is_worth_it(
            forfeited,
            protected,
            rewrite.break_cost,
            rewrite.whole,
            fetches,
            self.req.pricing(),
        ) {
            log_kept(&demanded, &demand, &rewrite, &growth);
            self.report_kept(&demanded, work);
            self.ship(&mut messages[index], original, selective, work);
        } else {
            if mixed {
                // The newly fetched fragment stays elided; its pinned
                // siblings stay where an earlier turn put them.
                self.report_kept(&demand.pinned, work);
                self.ship(&mut messages[index], original, pinned_shape, work);
            }
            self.log_refused(&demanded, &demand, &rewrite, &growth);
        }
    }

    /// Which fragments are at stake, and how often they have been asked for.
    fn weigh_demand(&self, work: &Work) -> Demand {
        // Unknown counts read as one demand; `u32::MAX` is a fragment an
        // earlier turn already shipped whole, or one read again here. The
        // second is pinned because the decision is the history's, not the
        // turn's: priced again as the message ages, it would flip, and the
        // flip would rewrite it.
        let demand_of = |id: &RefId| {
            if work.read_again.contains(id) {
                return u32::MAX;
            }
            self.req
                .fetches
                .iter()
                .find(|(other, _)| other == id)
                .map_or(1, |(_, n)| *n)
        };
        // Only the fragments this message would re-elide, and only the ones
        // already fetched back or read again. A fetched fragment is weighed
        // where this request first elides it, as it always was: the proxy
        // pins a promotion by handle across the conversation, so keeping a
        // later copy of it would pin, and so rewrite, the first.
        let here: Vec<(RefId, u32)> = self.refs.pairs()[work.inline_mark.pairs..]
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| self.req.keep_inline.contains(id) && !work.read_again.contains(id))
            .chain(work.read_again.iter().copied())
            .map(|id| (id, self.fragment_tokens(&id, &work.role)))
            .collect();
        let pinned: Vec<RefId> = here
            .iter()
            .filter(|(id, _)| demand_of(id) == u32::MAX)
            .map(|(id, _)| *id)
            .collect();
        // A promotion buys only the fragments not already inline. Their
        // pinned siblings' rewrite was paid on the turn that pinned them,
        // and lending a newly fetched neighbour their unbounded demand let
        // one fetch of 309 tokens re-write message 14 of a conversation
        // 22,528 cached tokens behind it (`ret-off` run of 2026-11-09).
        let unpinned = here.iter().filter(|(id, _)| !pinned.contains(id));
        let protected: u32 = if pinned.len() < here.len() {
            unpinned.clone().map(|(_, tokens)| *tokens).sum()
        } else {
            here.iter().map(|(_, tokens)| *tokens).sum()
        };
        // The most-demanded fragment the rewrite buys decides it: promoting
        // the message serves all of them, so the one asked for most often
        // is what the rewrite is worth.
        let fetches: u32 = unpinned
            .map(|(id, _)| demand_of(id))
            .max()
            .or_else(|| (!here.is_empty()).then_some(u32::MAX))
            .unwrap_or(0);
        Demand {
            here,
            pinned,
            protected,
            fetches,
        }
    }

    /// What promoting costs at the provider, whatever is shipped in its place.
    fn price_rewrite(&self, index: usize, messages: &[Message], demand: &Demand) -> Rewrite {
        // Everything after this message, which a rewrite here makes the
        // provider read again, and the whole prompt it is a fraction
        // of. Counted on what the messages hold right now: the ones
        // already past have shipped in their final form, and the ones
        // still ahead can only shrink, so the ratio errs towards
        // admitting rather than refusing.
        let (break_cost, beyond_lookback) = tokens_a_rewrite_rereads(messages, index);
        // In provider tokens, like `break_cost`: the ratio between the
        // two is the whole decision, and pricing both in the text the
        // engine can read overstated it wherever the system prompt,
        // tool schemas and tool calls are most of the prompt.
        let whole: u32 = messages
            .iter()
            .map(billed_tokens)
            .sum::<u32>()
            .saturating_add(self.req.outside_tokens);
        // Whether the rewrite is repaid, before any representation is
        // priced. When it is not, no candidate can change the answer,
        // and building one re-parses a large source message on every
        // turn of a conversation that keeps fetching from it — 37
        // refusals of one message in a single afull89 trial.
        let repaid = keeping_it_inline_is_worth_it(
            0,
            demand.protected,
            break_cost,
            whole,
            demand.fetches,
            self.req.pricing(),
        );
        Rewrite {
            break_cost,
            beyond_lookback,
            whole,
            repaid,
        }
    }

    /// The message compressed with the bodies in `keep` left inline, or `None`
    /// when only the original will do.
    fn candidate(
        &self,
        original: &MessageContent,
        role: &str,
        opts: &EngineOptions,
        keep: &[RefId],
    ) -> Option<Candidate> {
        let mut refs = self.refs.scratch();
        let (content, kinds) =
            compress_preserving_code(original, role, opts, self.req, keep, &mut refs)?;
        Some(Candidate {
            content,
            kinds,
            refs,
        })
    }

    /// Name the fetched fragments among `ids` as kept inline.
    fn report_kept(&mut self, ids: &[RefId], work: &Work) {
        // Only fetched fragments are reported as kept: the proxy pins
        // what it reads there across the conversation, and a body read
        // twice is demand for the later copy, not the first.
        let req = self.req;
        self.kept_inline_ids.extend(
            ids.iter()
                .copied()
                .filter(|id| req.keep_inline.contains(id) && !work.read_again.contains(id)),
        );
    }

    /// Put `candidate`, or the original where there is none, in place of what
    /// the compressors made of the message.
    fn ship(
        &mut self,
        message: &mut Message,
        original: MessageContent,
        candidate: Option<Candidate>,
        work: &mut Work,
    ) {
        self.refs.rollback(work.inline_mark);
        work.compressed_here = if let Some(candidate) = candidate {
            message.content = candidate.content;
            work.applied = candidate.kinds;
            self.refs.adopt(candidate.refs);
            true
        } else {
            message.content = original;
            false
        };
        work.kept_inline = true;
    }

    /// Say that the promotion was refused, as loudly as it matters.
    fn log_refused(&self, demanded: &[RefId], demand: &Demand, rewrite: &Rewrite, growth: &Growth) {
        // Said out loud, because the consequence is that the model
        // may ask for this fragment again and spend another round
        // doing it. The same reasoning put the ranged-retrieval
        // salvage on `warn`: two paid runs narrowed nothing at all
        // while it was a `debug`.
        // Said out loud only while the fragment is in current
        // demand. A refusal re-taken every turn for a fragment
        // nobody has asked for in the demand window is the rule
        // working, and 60 of aset-check03's 74 warnings were that.
        let Demand {
            protected, fetches, ..
        } = *demand;
        let Rewrite {
            break_cost,
            beyond_lookback,
            whole,
            repaid,
        } = *rewrite;
        let Growth {
            forfeited,
            selective,
        } = *growth;
        if fetches > 0 {
            tracing::warn!(
                handles = ?demanded,
                // `forfeited` is priced on the whole original when the
                // rewrite already failed, so it cannot name the reason.
                reason = if repaid { "inline_growth" } else { "prefix_rewrite" },
                selective,
                forfeited,
                protected,
                break_cost,
                whole,
                fetches,
                hit_per_mille = self.req.cache_hit_per_mille,
                needed = fetches_to_repay_a_break(break_cost, whole, self.req.pricing()),
                rewrite_ppm = self.req.pricing().rewrite_ppm,
                round_ppm = self.req.pricing().round_ppm,
                budget = KEEP_INLINE_MAX_FORFEIT,
                beyond_lookback,
                "keeping a fetched fragment inline would cost more than \
                 it protects; compressing it again"
            );
        } else {
            tracing::debug!(
                handles = ?demanded,
                "a fetched fragment is out of current demand; compressing it again"
            );
        }
    }
}

/// Say that fragments were kept, once for each real decision.
fn log_kept(demanded: &[RefId], demand: &Demand, rewrite: &Rewrite, growth: &Growth) {
    let Demand {
        protected, fetches, ..
    } = *demand;
    let Rewrite {
        break_cost,
        beyond_lookback,
        whole,
        ..
    } = *rewrite;
    let Growth {
        forfeited,
        selective,
    } = *growth;
    // A pinned promotion is re-kept on every later turn with
    // `u32::MAX` demands; logging each at `info` buried the 11
    // real decisions of aset-check02 under 441 repeats.
    if fetches == u32::MAX {
        tracing::debug!(handles = ?demanded, "keeping pinned fragments inline");
    } else {
        tracing::info!(
            handles = ?demanded, fetches, forfeited, protected,
            break_cost, whole, beyond_lookback,
            selective,
            "keeping demanded fragments inline"
        );
    }
}
