import asyncio
import json
import os
import time
import unittest
from unittest.mock import AsyncMock, patch

from fastapi import HTTPException
from fastapi.testclient import TestClient

from positions_parser import parse_plans
from test_main import payload, plan
from main import (
    MAX_CONCURRENT_BROWSERS,
    PlanPayload,
    PositionsRequest,
    POSITIONS_PATH,
    positions,
    _acquire_browser_slot,
    _release_browser_slot,
    PENDING_TTL_SECONDS,
    TokenCollector,
    _close_resources,
    _decode_session,
    _encode_session,
    _new_browser,
    _pending,
    app,
)


class FakeResource:
    def __init__(self, method: str):
        self.method = method
        self.calls = 0

    async def close(self):
        if self.method != "close":
            raise AssertionError("unexpected close")
        self.calls += 1

    async def stop(self):
        if self.method != "stop":
            raise AssertionError("unexpected stop")
        self.calls += 1


class FailingResource:
    async def close(self):
        raise RuntimeError("close failed")


class FakeRequest:
    def __init__(self, url: str, headers: dict):
        self.url = url
        self.headers = headers


class SessionEncodingTest(unittest.TestCase):
    def test_round_trips_the_storage_state_and_bearer(self):
        raw = _encode_session({"cookies": []}, "noeprd token")
        storage_state, token = _decode_session(raw)
        self.assertEqual(storage_state, {"cookies": []})
        self.assertEqual(token, "noeprd token")

    def test_a_session_without_a_bearer_is_unusable(self):
        for broken in ("not-json", "[]", '{"storageState": {}}', '{"token": "t"}'):
            with self.assertRaises(HTTPException) as raised:
                _decode_session(broken)
            self.assertEqual(raised.exception.detail, "INVALID_DATA")


class TokenCollectorTest(unittest.TestCase):
    def test_captures_the_bearer_off_an_authenticated_call(self):
        collector = TokenCollector()
        collector._on_request(FakeRequest(
            "https://epargnant.amundi-ee.com/api/individu/dispositifsMulti",
            {"x-noee-authorization": "noeprd token"},
        ))
        self.assertEqual(collector.token, "noeprd token")

    def test_ignores_unauthenticated_and_headerless_traffic(self):
        collector = TokenCollector()
        collector._on_request(FakeRequest(
            "https://epargnant.amundi-ee.com/public/config", {"x-noee-authorization": "x"}
        ))
        collector._on_request(FakeRequest(
            "https://epargnant.amundi-ee.com/api/individu/operations", {}
        ))
        self.assertIsNone(collector.token)

    def test_keeps_the_first_bearer_it_saw(self):
        collector = TokenCollector()
        for value in ("first", "second"):
            collector._on_request(FakeRequest(
                "https://epargnant.amundi-ee.com/api/individu/dispositifsMulti",
                {"x-noee-authorization": value},
            ))
        self.assertEqual(collector.token, "first")


class ResponseModelTest(unittest.TestCase):
    """The parser feeds PlanPayload directly, so its output must validate.

    Shaped like a real dispositifsMulti response: most fund lines are catalogue
    entries the employee does not hold, carrying nulls throughout.
    """

    def test_parser_output_satisfies_the_response_model(self):
        held = {
            "libelleFonds": "Amundi Label Actions Solidaires ESR",
            "codeIsin": "FR0010405035", "nbParts": 12.3456, "vl": 100.0,
            "mtBrut": 1234.56, "mtPMV": 34.56,
        }
        catalogue = {
            "libelleFonds": "Fonds proposé non détenu", "codeIsin": None,
            "nbParts": None, "vl": None, "mtBrut": None, "mtPMV": None,
        }
        payload = {"count": 2, "listPositionsSalarieDispositifsDto": [
            {"codeDispositif": "PEG001", "libelleDispositif": "Plan d'Épargne Groupe",
             "typeDispositif": "PEG", "nomEntreprise": "ACME SA", "mtBrut": 1234.56,
             "positionsSalarieFondsDto": [catalogue, held, catalogue]},
            {"codeDispositif": "OLD", "libelleDispositif": "PERCO ancien",
             "typeDispositif": "PERCO", "nomEntreprise": "OLDCO", "mtBrut": 0,
             "positionsSalarieFondsDto": [catalogue]},
        ]}

        plans = [PlanPayload.model_validate(plan) for plan in parse_plans(payload)]

        self.assertEqual(len(plans), 1)
        self.assertEqual(plans[0].externalId, "PEG001")
        self.assertEqual(plans[0].planKind, "PEG")
        self.assertTrue(plans[0].snapshotComplete)
        self.assertEqual(len(plans[0].positions), 1)
        self.assertEqual(plans[0].positions[0].isin, "FR0010405035")


class BrowserSlotTest(unittest.IsolatedAsyncioTestCase):
    """A refused slot must not be given back, or capacity leaks upward."""

    async def test_capacity_is_bounded_and_returned(self):
        for _ in range(MAX_CONCURRENT_BROWSERS):
            await _acquire_browser_slot()

        with self.assertRaises(HTTPException) as raised:
            await _acquire_browser_slot()
        self.assertEqual(raised.exception.status_code, 503)
        self.assertEqual(raised.exception.detail, "UPSTREAM_UNAVAILABLE")

        for _ in range(MAX_CONCURRENT_BROWSERS):
            await _release_browser_slot()
        await _acquire_browser_slot()
        await _release_browser_slot()

    async def test_releasing_more_than_was_taken_does_not_create_capacity(self):
        for _ in range(MAX_CONCURRENT_BROWSERS + 3):
            await _release_browser_slot()
        for _ in range(MAX_CONCURRENT_BROWSERS):
            await _acquire_browser_slot()
        with self.assertRaises(HTTPException):
            await _acquire_browser_slot()
        for _ in range(MAX_CONCURRENT_BROWSERS):
            await _release_browser_slot()


class FakeContext:
    def __init__(self):
        self.handlers = {}

    async def route(self, pattern, handler):
        pass

    def on(self, event, handler):
        self.handlers[event] = handler


class FakeBrowser:
    async def new_context(self, **kwargs):
        return FakeContext()


class FakeChromium:
    def __init__(self):
        self.launch_kwargs = None

    async def launch(self, **kwargs):
        self.launch_kwargs = kwargs
        return FakeBrowser()


class FakePlaywright:
    def __init__(self):
        self.chromium = FakeChromium()


class BrowserProxyTest(unittest.IsolatedAsyncioTestCase):
    """Interactive login uses the operator's proxy."""

    async def launch_kwargs(self, env):
        pw = FakePlaywright()
        with patch.dict(os.environ, env):
            await _new_browser(pw)
        await _release_browser_slot()
        return pw.chromium.launch_kwargs

    async def test_the_browser_is_launched_with_the_environment_proxy(self):
        kwargs = await self.launch_kwargs({"HTTPS_PROXY": "http://egress:3128", "NO_PROXY": "localhost"})
        self.assertEqual(kwargs["proxy"], {"server": "http://egress:3128", "bypass": "localhost"})

    async def test_no_proxy_variable_means_a_direct_browser(self):
        cleared = {name: "" for name in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy")}
        kwargs = await self.launch_kwargs(cleared)
        self.assertIsNone(kwargs["proxy"])


class PositionsTransportTest(unittest.IsolatedAsyncioTestCase):
    async def test_saturated_reads_fail_before_starting_another_driver(self):
        slots = asyncio.BoundedSemaphore(1)
        request = PositionsRequest(sessionState=_encode_session({"cookies": []}, "synthetic"))
        with patch("main._position_slots", slots), patch("main.async_playwright") as driver:
            async with slots:
                with self.assertRaises(HTTPException) as caught:
                    await positions(request)
                self.assertEqual((caught.exception.status_code, caught.exception.detail), (503, "UPSTREAM_UNAVAILABLE"))
                driver.assert_not_called()
                self.assertTrue(slots.locked())

    async def test_real_request_uses_only_the_saved_session_without_launching_chromium(self):
        requests = []
        reply = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"

        async def receive(reader, writer):
            requests.append((await reader.readuntil(b"\r\n\r\n")).decode().lower())
            body = json.dumps(payload(plan())).encode()
            writer.write(reply + b"Connection: close\r\n\r\n" + body)
            await writer.drain()
            writer.close()

        cookie = {"name": "saved", "value": "one", "domain": "127.0.0.1", "path": "/",
                  "secure": False, "httpOnly": True, "expires": -1, "sameSite": "Lax"}
        session = _encode_session({"cookies": [cookie], "origins": []}, "synthetic")
        async with await asyncio.start_server(receive, "127.0.0.1", 0) as server:
            port = server.sockets[0].getsockname()[1]
            with (
                patch("main.BASE_URL", f"http://127.0.0.1:{port}"),
                patch("main.proxy_from_env", return_value=None),
                patch("main._browsers", MAX_CONCURRENT_BROWSERS),
                patch("main._new_browser", side_effect=AssertionError("positions launched a browser")),
            ):
                plans = await positions(PositionsRequest(sessionState=session))
                reply = b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\n"
                other = _encode_session({"cookies": []}, "other")
                with self.assertRaises(HTTPException) as redirected:
                    await positions(PositionsRequest(sessionState=other))
                self.assertEqual(redirected.exception.detail, "UPSTREAM_FORMAT_CHANGED")
        self.assertEqual([p.externalId for p in plans], ["PEG001"])
        self.assertEqual(len(requests), 2)
        self.assertTrue(requests[0].startswith(f"get {POSITIONS_PATH.lower()} "))
        self.assertIn("\r\nx-noee-authorization: synthetic\r\n", requests[0])
        self.assertIn("\r\ncookie: saved=one\r\n", requests[0])
        self.assertIn("\r\nx-noee-authorization: other\r\n", requests[1])
        self.assertNotIn("\r\ncookie:", requests[1])


class PendingAuthenticationLifecycleTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        await _pending.close_all()

    async def asyncTearDown(self):
        await _pending.close_all()

    async def test_expired_attempts_are_swept_and_their_browsers_closed(self):
        context, browser, playwright = FakeResource("close"), FakeResource("close"), FakeResource("stop")
        await _pending.put("stale", {
            "context": context, "browser": browser, "playwright": playwright,
            "created_at": time.time() - PENDING_TTL_SECONDS - 1,
        })

        await _pending.expire()

        self.assertNotIn("stale", _pending)
        self.assertEqual((context.calls, browser.calls, playwright.calls), (1, 1, 1))

    async def test_a_browser_that_refuses_to_close_does_not_break_cleanup(self):
        await _close_resources(FailingResource(), None, None)


class ContractTest(unittest.TestCase):
    def setUp(self):
        key_patch = patch.dict(os.environ, {"APP_SIDECAR_API_KEY": "test-key"})
        key_patch.start()
        self.addCleanup(key_patch.stop)
        self.client = TestClient(app, headers={"X-Picsou-Sidecar-Key": "test-key"})

    def test_a_gateway_outage_can_be_retried_unless_the_bank_asks_us_to_wait(self):
        session = _encode_session({"cookies": []}, "synthetic")
        client = AsyncMock()
        failed = client.get.return_value
        failed.ok = False
        failed.status = 503
        with (
            patch("main.async_playwright") as driver,
            patch.dict(os.environ, {"HTTPS_PROXY": "http://egress:3128", "NO_PROXY": "localhost"}),
        ):
            create = driver.return_value.__aenter__.return_value.request.new_context = AsyncMock(return_value=client)
            for headers in ({}, {"retry-after": "120"}):
                failed.headers = headers
                response = self.client.post("/positions", json={"sessionState": session})
                self.assertEqual(response.status_code, 502)
                self.assertEqual("X-Picsou-Upstream-Transient" in response.headers, not headers)

        self.assertEqual(create.await_args.kwargs["proxy"], {"server": "http://egress:3128", "bypass": "localhost"})
        self.assertEqual(client.get.await_args.kwargs["max_redirects"], 0)
        self.assertEqual(client.dispose.await_count, 2)

    def test_an_unknown_attempt_reports_an_expired_authentication(self):
        response = self.client.post("/complete", json={"processId": "gone"})
        self.assertEqual(response.status_code, 410)
        self.assertEqual(response.json()["detail"], "AUTH_ATTEMPT_EXPIRED")

    def test_refused_session_stays_expired_even_when_the_driver_fails_to_dispose(self):
        session = _encode_session({"cookies": []}, "synthetic")
        client = AsyncMock()
        client.dispose.side_effect = RuntimeError("cleanup failed")
        with patch("main.async_playwright") as driver:
            driver.return_value.__aenter__.return_value.request.new_context = AsyncMock(return_value=client)
            for status in (401, 403):
                client.get.return_value.status = status
                response = self.client.post("/positions", json={"sessionState": session})
                self.assertEqual((response.status_code, response.json()), (401, {"detail": "SESSION_EXPIRED"}))
        self.assertEqual(client.get.await_count, 2)
        self.assertEqual(client.dispose.await_count, 2)

    def test_a_malformed_code_is_reported_as_an_invalid_otp(self):
        response = self.client.post("/complete", json={"processId": "p", "code": "12"})
        self.assertEqual(response.status_code, 400)
        self.assertEqual(response.json()["detail"], "INVALID_OTP")

    def test_unexpected_fields_are_refused(self):
        response = self.client.post(
            "/initiate", json={"login": "a", "password": "b", "website": "tc"}
        )
        self.assertEqual(response.status_code, 400)
        self.assertEqual(response.json()["detail"], "INVALID_DATA")


if __name__ == "__main__":
    unittest.main()
