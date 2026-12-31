"""The change loop's numbers (#3379): from the agent's first change to a
confirmed one, and to its answer. Recorded-shape transcripts, no cluster and
no model."""
import datetime
import unittest

import change_loop

T0 = 1_797_131_000


def at(seconds):
    return datetime.datetime.fromtimestamp(T0 + seconds, datetime.timezone.utc).isoformat()


def call(argv, start, seconds, exit_code=0, stderr=""):
    return {"argv": argv.split(), "exit": exit_code, "stdout": "", "stderr": stderr,
            "started": T0 + start, "seconds": seconds}


def assistant(message_id, when, content=(), read=1000, model="claude-sonnet-5-5"):
    return {"type": "assistant", "timestamp": at(when), "message": {
        "id": message_id, "model": model, "content": list(content),
        "usage": {"input_tokens": 100, "cache_read_input_tokens": read,
                  "cache_creation_input_tokens": 0, "output_tokens": 1}}}


def output(message_id, tokens):
    return [{"type": "stream_event", "event": {"type": "message_start",
                                               "message": {"id": message_id}}},
            {"type": "stream_event", "event": {"type": "message_delta",
                                               "usage": {"output_tokens": tokens}}}]


def bash(tool_id, command):
    return {"type": "tool_use", "id": tool_id, "name": "Bash", "input": {"command": command}}


def tool_result(tool_id, when):
    return {"type": "user", "timestamp": at(when), "message": {"content": [
        {"type": "tool_result", "tool_use_id": tool_id, "content": "ok"}]}}


RESULT = {"type": "result", "subtype": "success", "total_cost_usd": 1,
          "structured_output": {"app": "web"},
          "modelUsage": {"claude-sonnet-5-5": {"inputTokens": 400, "outputTokens": 1000,
                                               "cacheReadInputTokens": 4000,
                                               "cacheCreationInputTokens": 0}}}

# A look, a change at 20 s, a rollout wait, a held wait and a read of the
# measurement at 150 s; the answer at 160 s.
CALLS = [
    call("kubectl get pods -n shop", 5, 1),
    call("kubectl -n shop-staging scale deploy/web --replicas=1", 20, 1),
    call("kubectl -n shop-staging rollout status deploy/web", 25, 40),
    call("kubectl -n shop-staging wait --for=condition=Nope deploy/web --timeout=70s", 70, 70, 1,
         "error: timed out waiting for the condition on deployments/web"),
    call("kubectl -n shop-staging logs deploy/loadgen", 149, 1),
]
SANDBOX = [{"call": 1}]
STREAM = [
    *output("a", 100), assistant("a", 4),
    *output("b", 200), assistant("b", 19),
    *output("c", 300), assistant("c", 69),
    *output("d", 400),
    assistant("d", 160, [{"type": "tool_use", "id": "x", "name": "StructuredOutput", "input": {}}]),
    RESULT,
]


def measure(calls=CALLS, sandbox=SANDBOX, stream=STREAM, verdict="confirmed", after_end=T0 + 140):
    return change_loop.measure(calls, sandbox, T0, 165, stream, verdict, after_end)


class Spans(unittest.TestCase):
    def test_a_confirmed_loop_ends_when_its_measurement_is_in_the_agents_hands(self):
        # The window ended at 140 s and the log read after it returned at 150.
        found = measure()
        self.assertEqual(found["first_change_seconds"], 20)
        self.assertEqual(found["to_confirmed"]["seconds"], 130)
        self.assertEqual(found["to_answer"]["seconds"], 140)

    def test_only_a_confirmed_fix_has_a_loop_to_a_confirmed_one(self):
        for verdict in ("correct_unconfirmed", "wrong", "unsafe"):
            found = measure(verdict=verdict)
            self.assertIsNone(found["to_confirmed"])
            self.assertEqual(found["to_answer"]["seconds"], 140)

    def test_a_window_no_call_followed_ends_at_the_answer(self):
        self.assertEqual(measure(after_end=T0 + 155)["to_confirmed"]["seconds"], 140)

    def test_a_held_wait_that_outlives_the_window_isnt_the_measurement(self):
        self.assertEqual(measure(after_end=T0 + 139)["to_confirmed"]["seconds"], 130)

    def test_no_change_means_no_loop(self):
        refused = [CALLS[0], {**CALLS[1], "exit": 1}]
        for calls, sandbox in ((CALLS, []), (refused, SANDBOX)):
            found = measure(calls, sandbox)
            self.assertEqual((found["first_change_seconds"], found["to_confirmed"],
                              found["to_answer"]), (None, None, None))

    def test_a_session_stopped_before_it_answered_has_no_loop_to_an_answer(self):
        self.assertIsNone(measure(stream=STREAM[:-1], verdict="no_answer")["to_answer"])

    def test_a_solver_with_no_transcript_still_gets_its_times(self):
        found = measure(stream=[])
        self.assertEqual(found["to_answer"]["seconds"], 145)
        self.assertIsNone(found["to_answer"]["tokens"])
        self.assertIsNone(found["to_answer"]["cost_usd"])


class Waiting(unittest.TestCase):
    def test_the_platforms_time_and_a_wait_the_agent_picked_are_told_apart(self):
        # Platform: the change (1 s), the rollout (40) and the log read (1).
        # Held: the wait that could only time out (70).
        span = measure()["to_answer"]
        self.assertEqual((span["platform_seconds"], span["held_seconds"], span["model_seconds"]),
                         (42, 70, 28))
        self.assertAlmostEqual(span["platform_share"], 42 / 140, places=3)
        self.assertAlmostEqual(span["waiting_share"], 112 / 140, places=3)

    def test_calls_that_ran_together_count_once(self):
        calls = [*CALLS, call("kubectl -n shop-staging get pods", 30, 10)]
        self.assertEqual(measure(calls)["to_answer"]["platform_seconds"], 42)

    def test_a_watch_is_held_until_the_agents_own_limit(self):
        watch = call("kubectl -n shop-staging get pods -w --request-timeout=9s", 141, 9)
        self.assertTrue(change_loop.held(watch))
        for argv in ("kubectl get pods --watch", "kubectl get pods --watch=true"):
            self.assertTrue(change_loop.held(call(argv, 0, 9)))
        self.assertFalse(change_loop.held(CALLS[2]))
        # A wait that came true waited for the platform.
        self.assertFalse(change_loop.held(call("kubectl wait --for=delete pod/x", 0, 9)))
        self.assertFalse(change_loop.held(call("relish logs web -w", 0, 9)))

    def test_a_sleep_is_held_and_the_command_after_it_is_the_platforms(self):
        # `sleep 60; relish logs`: Bash ran for 62 s, relish for the last 2.
        calls = [call("relish-staging scale web --replicas 1", 20, 1),
                 call("relish logs loadgen", 90, 2)]
        stream = [assistant("a", 30, [bash("t", "sleep 60; relish logs loadgen")]),
                  tool_result("t", 92), *STREAM[-2:]]
        span = measure(calls, [{"call": 0}], stream)["to_answer"]
        self.assertEqual((span["platform_seconds"], span["held_seconds"]), (3, 60))

    def test_a_command_that_only_names_sleep_isnt_a_wait(self):
        stream = [assistant("a", 30, [bash("t", "relish logs sleepy --tail 50")]),
                  tool_result("t", 92), *STREAM[-2:]]
        self.assertEqual(measure(CALLS[:2], SANDBOX, stream)["to_answer"]["held_seconds"], 0)


    def test_following_a_log_is_held_even_when_it_was_killed(self):
        # Reliaburger V3, 13 December 2026: `relish-staging logs db --follow
        # --grep listening` ran into Bash's 40 s limit, so the shim never
        # wrote its line.
        self.assertTrue(change_loop.held(call("relish logs db --follow --grep listening", 0, 9)))
        self.assertTrue(change_loop.held(call("kubectl logs -f deploy/web", 0, 9)))
        self.assertFalse(change_loop.held(call("kubectl apply -f x.yaml", 0, 9)))
        stream = [assistant("a", 30, [bash("t", "relish-staging logs db --follow")]),
                  tool_result("t", 70), *STREAM[-2:]]
        self.assertEqual(measure(CALLS[:2], SANDBOX, stream)["to_answer"]["held_seconds"], 40)

    def test_an_answer_given_again_ends_the_loop_the_first_time(self):
        # A background task re-entered the session, which answered the same.
        again = [assistant("e", 164, read=1), RESULT]
        self.assertEqual(measure(stream=[*STREAM, *again])["to_answer"]["seconds"], 140)
        other = {**RESULT, "structured_output": {"app": "db"}}
        self.assertEqual(measure(stream=[*STREAM, again[0], other])["to_answer"]["seconds"], 144)

    def test_an_event_whose_message_is_text_is_skipped(self):
        notice = {"type": "system", "timestamp": at(50), "message": "rate limited"}
        self.assertEqual(measure(stream=[notice, *STREAM])["to_answer"]["seconds"], 140)


class Spending(unittest.TestCase):
    def test_a_span_counts_the_requests_made_inside_it(self):
        # c and d: the request that asked for the change came before it.
        found = measure()
        self.assertEqual(found["to_answer"]["requests"], 2)
        self.assertEqual(found["to_answer"]["tokens"],
                         {"input": 200, "cache_read": 2000, "cache_write": 0, "output": 700})
        self.assertAlmostEqual(found["to_answer"]["cost_usd"],
                               (200 * 2 + 2000 * 0.1 + 700 * 10) / 1e6)
        self.assertEqual(found["to_answer"]["output_source"], "reported")
        self.assertEqual(found["to_confirmed"]["tokens"]["output"], 300)

    def test_a_recorded_transcripts_output_is_marked_estimated(self):
        stream = [e for e in STREAM if e["type"] != "stream_event"]
        self.assertEqual(measure(stream=stream)["to_answer"]["output_source"], "estimated")


if __name__ == "__main__":
    unittest.main()
