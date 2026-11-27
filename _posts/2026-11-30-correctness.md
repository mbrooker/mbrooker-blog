---
layout: post
title: "A Correctness Approach for Modern Systems Software"

---
{{ page.title }}
================

<p class="meta">In 2026. Next year, who knows?</p>

When I speak to AWS customers, especially developers and technology leaders, the most common question I get is: how do I ship high quality code now? Or it's variants: how do I avoid shipping slop? What does testing look like now? Do I still need code review for quality? Etc.

This is an important question for software of all kinds, but most critical for what I'd call *systems software*. The low-level components that we build other components on top of. Databases, schedulers, object stores. That kind of thing.

In this post, I dive into [lease client](https://github.com/marcbrooker/lease-client), a distributed lock client backed by Aurora DSQL or DynamoDB. *lease client* is a useful piece of software in its own right (the [Java predecessor](https://github.com/awslabs/amazon-dynamodb-lock-client) has over 500 stars), but I primarily built it as an example of what I consider today's best practices for building correct systems software.

This code is likely to have the lowest bug density of any code I've written in 30 years of writing software for money. And that's despite me not having read or reviewed a single line of the implementation.

This post dives into the approach, the tools I used, and the remaining gaps.

But first: is this *overengineering*? I think not, for two reasons. First, components like this have an awful lot of leverage. If they have bugs, everything on top of them behaves in an unexpected way. Second, this approach is not particularly expensive. Probably three hours of my time, and a day of [Kiro](https://kiro.dev/)'s time was all it took. That's less time than it would have taken me to dash out a solid first release two years ago, and the quality bar here is much higher.

Let's dive into the tools.

## The Tools

**The Spec**. The spec lays out what the client does, its assumptions, and the properties it needs to hold. Everything else grows from the spec. What I mean when I say that this code is *correct* is that it matches the spec. For that to be a useful property, the spec must match the expectations of programmers using this library.

At a high level, the spec is broken into four parts: the *properties* (what we want to hold true), some *assumptions* (things we assume to be true), a structured text description of the protocol, and a *semantics* for the services we build on (i.e. how we expect DSQL and DynamoDB to behave).

**Rust**. All of the runtime code is written in safe Rust, which provides a set of basic memory safety properties that help avoid basic issues in the code. We enforce the use of no `unsafe` at build time.

**Design**. The code is split into two crates: a no-IO [core](https://github.com/marcbrooker/lease-client/tree/main/crates/lock-core) containing the implementation of the lease algorithm, and a [client](https://github.com/marcbrooker/lease-client/tree/main/crates/lock-client) containing the DSQL and DynamoDB interactions. Both need to be correct, but separating the core allows us to focus correctness work on the fundamental protocol without the messiness of the real world.

**Direct proof**. We use the [Aeneas](https://aeneasverif.github.io/projects/) tool chain to translate Rust into Lean (via a few intermediate representations). This approach allows us to prove critical properties of the *actual core code*, not some abstract model of the code. We prove that the core code does not panic, that it implements core timing logic correctly, and some other key properties. This proof depends on the soundness of the Aeneas tool chain.

**Bounded Model Checking**. We use [Veil](https://veil.dev/) on a model of the protocol and source code to check that the protocol we have implemented behaves correctly. Some of this work is done with bounded model checking, rather than proof: essentially an exhaustive but depth-limited breadth-first search of the state space that checks at each step that no safety properties have been violated. This approach is conceptually similar to how TLC checks [TLA+](https://lamport.azurewebsites.net/tla/tla.html) code (although many users run TLC unbounded, so it explores the whole state space). Bounded model checking allows us to check concurrency and failure properties that are difficult to prove in Aeneas's model.

{% highlight lean %}
ghost relation valid (c : client) := holds c ∧ now ≤ stamp c + holdMax

-- P1: at most one client holds a lease it judges valid.
safety [mutual_exclusion] checkMutex → (valid C ∧ valid D → C = D)
{% endhighlight %}

**Refinement**. We build a [refinement proof](https://lamport.azurewebsites.net/pubs/abadi-existence.pdf) in Lean which links the abstract Veil model and the model Aeneas extracted from the code. This allows us to use Veil's proof capabilities to prove (via inductive invariants) some of the temporal properties of the code. Unlike the bounded model checking results, these are real proofs. The most critical property we prove on this path is *P1*, our mutual exclusion property (within the bounds of our assumptions).

**Deterministic simulation**. Using [turmoil](https://docs.rs/turmoil/latest/turmoil/), we run deterministic simulation tests on the core library, and the DSQL and DynamoDB drivers. These tests inject failures, different timing conditions, and different patterns of API use. The tests run against simple simulations (mocks) of DynamoDB and DSQL.

**Runtime monitoring**. As the deterministic simulations run, we use the same Lean code that checks each state in our model checking phase to check that the simulation state is legal. Conceptually similar to [PObserve](https://github.com/p-org/PObserve), but at test time, this approach makes sure that the test oracle we use for deterministic simulation is correct.

**Mutation testing**. At the proof level, model checking level, and deterministic simulation testing level we check that the tests fail if things are changed. This helps us test whether our proof is vacuous (i.e. proves something uninteresting), and whether our model checking and simulation catches actual bugs.

**Unit testing**. No software correctness practice would be complete without some basic low-level unit tests. These are fast, cheap to run, and can easily find simple regressions in the code.

## What's Not Covered

**Assumptions**. By it's very nature, this code makes some assumptions about some things it depends on. Every proof and test is in context of these assumptions. If the assumptions don't hold, then the code is not correct. Some of these are pretty obvious.

> A7: Lock records are never deleted while any session or fenced resource might still use their fence.

Others come from the definition of *leases*, and are assumptions behind the very idea of using time for mutual exclusion.

> A1: Each client's monotonic clock runs at a rate within `[1-ρ, 1+ρ]` of real time.

**Dependencies**. We assume that the backend store, DSQL or DynamoDB, behave as documented in some key ways. Mostly this comes down to *linearizable reads*, and *compare-and-swap* working correctly. These aren't edge cases for either database, so we're not depending on unusual functionality here.

## Frequently Asked Questions

*Is this code bug free?* No, that seems unlikely. But, as I said above, I'm pretty sure this is the lowest bug density code I've ever written.

*How much expertise does it take to build this way?* Some, in knowing what you need to ask for in the first few prompts, but not much. You don't need to be able to read or write Lean, or even really know what terms like *proof* and *bounded model checking* mean exactly. In my mind, this is the biggest single technical advancement of the agentic coding era: advanced correctness tools are now usable by non-experts.

This was my first prompt:

> I want to build a version of https://github.com/awslabs/amazon-dynamodb-lock-client in Rust, supporting both DynamoDB and DSQL. I really want a great formal verification story. But it seems Verus doesn't work well with this kind of distributed thinking, and it's not clear how to connect a Lean+Veil story to the Rust code reliably. Maybe https://hydro.run/ would help. Let's start by brainstorming the approach to verification.

A bit of back-and-forth followed, but none of it requiring deep expertise.

*Why Aeneas and not Verus?* Aeneas seemed like a better fit for this kind of code, while Verus seems like a better fit for things that do more low-level bits-and-byte work (especially with *unsafe*). I'm not 100% sure I made the right decision here, but I do like Aeneas's approach.

*What about bugs in the prover? Don't people find Lean bugs all the time?* I'd recommend reading [Leo's posts on this topic](https://leodemoura.github.io/blog/2026-8-24-postmortem-for-the-kernel-soundness-bug-hunt/) and learning about the [verified kernels](https://leodemoura.github.io/blog/2026-10-15-lean-now-ships-with-verified-kernels/). But there are risks here: Lean could be broken, Unveil could be broken, Aeneas could be broken, our CPU could be broken, etc. If I was a mathematician, I'd be spending a bunch of time thinking about those things. But I'm an engineer, and so I get to do something much less absolute. I get to compare this to the past: is this a higher bar for correctness than what I could have achieved without these tools. The answer is unequivocally *yes*.

