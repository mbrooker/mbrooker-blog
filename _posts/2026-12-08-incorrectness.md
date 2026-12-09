---
layout: post
title: "Correct Software II: What Went Wrong"

related_posts:
  - "/2026/11/30/correctness.html"
  - "/2023/11/27/about-time.html"
  - "/2023/07/28/ds-testing.html"
dissimilar_posts:
  - "/2024/11/14/lambda-ten-years.html"
---
{{ page.title }}
================

<p class="meta">Liveness.</p>

In my last post on [Building Correct Systems Software](https://brooker.co.za/blog/2026/11/30/correctness.html) I described the work I'd done on testing and verifying [lease client](https://github.com/marcbrooker/lease-client), a time-based lock client for DynamoDB and DSQL. In the post, I said this:

> This code is likely to have the lowest bug density of any code I've written in 30 years of writing software for money. And that's despite me not having read or reviewed a single line of the implementation.

Since then, I've closed 37 issues, at least 35 of which were real. How did this small amount of low-bug density code come to have 35 issues? What did we miss? Did that change my opinion of the approach?

## What were the bugs, and where did they come from?

Of the 37 issues, only one was a real *safety* bug. More on that later. The others were a mix. Some documentation gaps, some proof coverage gaps, some build script bugs, some misunderstandings. The majority were to do with *liveness* ("something good eventually happens" to paraphrase Lamport) or timeousness, in two ways. 

* Issues where the client couldn't tolerate a fault, timeout, or reordering without making things worse. 
* Issues where lease take-over would take longer than expected.

Which raises the question of why we missed these liveness gaps. This comes down to two causes: lack of proof and testing coverage around liveness in the core, and a lack of following what I would consider distributed systems best practices (e.g. timeouts on every remote call). The lack of proof coverage, in turn, comes from a design decision we made early on to separate a pure and strongly-proven [core](https://github.com/marcbrooker/lease-client/tree/main/crates/lock-core) from a messier real-world [API](https://github.com/marcbrooker/lease-client/tree/main/crates/lock-client) and drivers.

That approach bore fruit on safety, but significantly less on liveness or timeousness.

## Improving coverage

In response to these issues, I've expanded on the [last post's approach](https://brooker.co.za/blog/2026/11/30/correctness.html) in a few ways, including:

* Expand [Shuttle](https://github.com/awslabs/shuttle) coverage to catch some thread safety and drop safety bugs.
* Expand the proofs to cover more of the timing and clock comparison logic, and the error classification logic (`cas_outcome`).
* Add exhaustive testing around drops (stop polling at every `await`) and remote calls (black hole every store call and check that we recover), with resource leak tests.
* Improved the test and validation scripts to stop treating runtime errors and platform errors as successes.
* Better simulation coverage (and validation of the simulation traces against the Veil code) around liveness.

None of these are fundamental changes to the approach, but each serves to block another exit, to prevent another source of bugs.

## Safety bugs: `fork`

The only bug I would convincingly call a *safety* bug is [#11](https://github.com/marcbrooker/lease-client/issues/11). A client used in a program that `fork`s would get a duplicate owner ID, leading to a direct violation of our core safety property:

> Two clients never both believe they hold the lock at the same moment.

Looking at the formal statement of our safety property from the Veil code gives a clue:

{% highlight lean %}
safety [mutual_exclusion] valid C ∧ valid D → C = D
{% endhighlight %}

This says "any two clients who believe they have a valid lease are the same client". If we `fork` and the id is re-used, then `C` and `D` could be "the same" in the sense that they have the same `id`, but different in that they are in different processes and aren't actually providing mutual exclusion.

The existence of this bug is a direct consequence of a gap in the spec. Nowhere in the spec did it promise `fork` safety, or consider `fork`. The fix is the same as it generally is in these cases: ditching the userspace PRNG in favor of using the system RNG. This is a little embarrassing, because I've even co-authored papers [on a closely related problem](https://arxiv.org/abs/2102.12892), and am a known hater of userspace PRNGs.

## Lessons

There's a lot of talk online right now about how the specification problem makes formal methods intractable. I think it's misguided, and that automatic spec building (*vibe speccing*?) works pretty well most of the time. But it's also true that our real safety gap came from a spec gap, which clearly points to spec completeness being a critical part of the overall picture.

Perhaps unsurprisingly to anybody, the majority of these bugs live in integration code. Integration with services. Integration with the OS. And in error handling code. It's well known that these tend to be the highest bug-density parts of systems (e.g. see [Yuan et al](https://www.usenix.org/conference/osdi14/technical-sessions/presentation/yuan)), and also the hardest to prove and test. I think Kiro and I were a little too conservative about pushing for deep testing in these places. My next project here I'm going to focus more of the effort into these integration spaces.

Issues like `fork` safety are super easy to miss, mostly don't bite, but can bite very badly when they do. This is a kind of composition debt: we have an OS mechanism that's OK by itself, and userspace PRNGs are (mostly) OK by themselves, but they compose together in really horrid ways. Having a bar for "you must be this tall to ride" that covers those kinds of things would be very useful.

I still don't know how to think about cancellation safety in Rust. It makes composing `async` code and building safe `async` libraries very tricky indeed, in ways that I completely didn't appreciate before. I don't feel like I yet understand all the issues there, and suspect it's going to remain a source of bugs in this code.

None of this changes my opinion on the approach. There's little software I've written in my career that I think would have held up nearly as well.

## Thanks

Finally, thanks to the [Ephyra](https://github.com/datadog-labs/ephyra) and [Specular](https://github.com/specular-org/Specular) folks for breaking my code. It's super exciting to see this explosion of innovation in bug-finding tools (along with our own [C2](https://www.aboutamazon.com/news/aws/aws-project-c2-finds-bugs-ai-models-miss) which inspired the original work).

## Conclusion

I believe that we're well set up to enjoy a golden age of software quality. Many people seem to look at the future and see slop, but I look at it and see it being easier than ever to build proven code, to find bugs, and to extensively test critical code bases. There have never been tools like this. It's an exciting time.

But we also need to not see any method as a panacea. Proof, testing, simulation, and bug finding are currently all needed to get to a high level of confidence in real non-trivial systems. Especially where concurrency, parallelism, and failures are part of the system behavior. We have new and powerful tools, but it's not yet time to trust anybody who says that their one tool will solve all your problems.


