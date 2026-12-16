"""Deterministic fault injection: never enumerate or query real hardware."""
import csv
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
from contextlib import nullcontext
from datetime import datetime, timedelta
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
from PySide6.QtCore import Qt, QSettings
from PySide6.QtWidgets import QApplication
import atk_query
import data_store as store
from atk_query import TargetQuery, MODEL
from battery_worker import BatteryWorker
from protocols import (
    BindingStore,
    DeviceRegistry,
    HidTransport,
    NanoFf05Codec,
    NearlinkCodec,
    Nordic52Codec,
    Nordic54Codec,
    make_device_uid,
    resolve_binding,
)
from protocols.types import DeviceLink
from research import analyze, chart_break, compute_cycle_metrics

APP = QApplication.instance() or QApplication([])
TEST_ROOT = Path(os.environ.get('ATK_TEST_TMP', str(Path(__file__).resolve().parents[1] / '.test-temp')))
TEST_ROOT.mkdir(parents=True, exist_ok=True)
TEST_SETTINGS = tempfile.TemporaryDirectory(dir=TEST_ROOT)


def isolated_settings(organization, application):
    # The two-string QSettings constructor selects the Windows registry.
    path = Path(TEST_SETTINGS.name) / organization / f"{application}.ini"
    return QSettings(str(path), QSettings.Format.IniFormat)


def setUpModule():
    unittest.enterModuleContext(patch('dashboard.QSettings', isolated_settings))

def packet(percent=95, voltage=4272, link=0):
    p = [8, 4, 0, 0, 0, 2, percent, link, voltage >> 8, voltage & 255, 0, 0, 0, 0, 0, 0, 0]
    p[-1] = (0x55 - sum(p)) % 256
    return p

def collection(path=b'fake-a', **changes):
    d = dict(vendor_id=0x373B, product_id=0x11D9, interface_number=1,
             usage_page=0xFF02, usage=2, path=path, serial_number='')
    d.update(changes)
    return d

def event(q='test-1', mode='auto', success=True):
    at = datetime.now().astimezone()
    return dict(query_id=q, mode=mode, manual=mode=='manual', connected=success,
                outcome='success' if success else 'timeout', receiver=True,
                receiver_visibility='present', at=at, started_at=at, completed_at=at,
                percent=95 if success else None, packet_valid=success, percent_valid=success,
                voltage_mv=4272 if success else None, voltage_raw=4272 if success else None,
                voltage_validation='candidate_in_range', charging=None, charging_state='unknown',
                elapsed_ms=1.0, name=MODEL.display_name, device_id='fake', status_byte=2, link_byte=0)

class DeviceLinkTests(unittest.TestCase):
    model = "atk_f1_v2_ultimate"

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.bindings = BindingStore(self.root / "bindings.json")
        self.wired = collection(path=b"paired-usb", product_id=0x11E4, serial_number="pair-usb")
        self.wireless = collection(path=b"paired-radio", serial_number="pair-radio")
        self.usb_uid = make_device_uid(0x373B, 0x11E4, "pair-usb", b"paired-usb")[0]
        self.radio_uid, basis = make_device_uid(0x373B, 0x11D9, "pair-radio", b"paired-radio")
        self.bindings.set_binding(device_uid=self.radio_uid, vid_pid="373B:11D9", selected_model_id=self.model,
                                  identity_basis=basis)
        self.link = DeviceLink(self.usb_uid, self.model, self.radio_uid, self.model)

    def test_paired_usb_wins_and_falls_back_to_only_its_receiver(self):
        devices = [self.wired, self.wireless]
        opened = []
        broken_usb = False

        class HidDevice:
            command = None

            def open_path(device, path):
                device.path = path
                opened.append(path)

            def write(device, message):
                if broken_usb and device.path == b"paired-usb":
                    raise OSError("disconnected during write")
                device.command = message[1]
                return len(message)

            def read(device, _length, timeout_ms=0):
                if device.command == 0x04:
                    return packet(percent=80, voltage=4160)
                if device.command == 0x10:
                    reply = [8, 0x10, 0, 0, 0, 2, 1, 8, *([0] * 9)]
                    reply[-1] = (0x55 - sum(reply)) % 256
                    return reply
                return []

            def close(device):
                pass

        transport = HidTransport(enumerate_fn=lambda: devices, device_factory=HidDevice,
                                 caps_probe=lambda _path: (17, 17))
        query = TargetQuery(transport=transport, binding_store=self.bindings,
                            legacy_history_probe=lambda: False, guard=lambda *_: nullcontext())
        self.assertEqual(query("unlinked", "auto", threading.Event())["device_uid"], self.radio_uid)
        self.bindings.set_link(self.link)
        opened.clear()
        self.assertEqual(query("usb", "auto", threading.Event())["device_uid"], self.usb_uid)
        self.assertEqual(opened, [b"paired-usb"])
        devices.remove(self.wired)
        self.assertEqual(query("unplugged", "auto", threading.Event())["device_uid"], self.radio_uid)
        devices.append(self.wired)
        self.assertEqual(query("replugged", "auto", threading.Event())["device_uid"], self.usb_uid)

        broken_usb = True
        opened.clear()
        recovered = query("unstable-usb", "auto", threading.Event())
        self.assertTrue(recovered["connected"])
        self.assertEqual(recovered["device_uid"], self.radio_uid)
        self.assertEqual(recovered["link_mode"], "wireless_dongle")
        self.assertEqual(opened, [b"paired-usb", b"paired-radio"])
        devices.remove(self.wireless)
        other = collection(path=b"other-radio", product_id=0x101B, serial_number="other-radio")
        devices.append(other)
        opened.clear()
        self.assertEqual(query("only-unrelated-radio", "auto", threading.Event())["outcome"], "write_error")
        self.assertEqual(opened, [b"paired-usb"])

    def test_link_is_one_to_one_and_model_reassignment_revokes_it(self):
        self.bindings.set_link(self.link)
        self.assertEqual(BindingStore(self.bindings.path).load_links()[self.radio_uid], self.link)
        with self.assertRaises(ValueError):
            self.bindings.set_link(DeviceLink("different-usb", self.model, self.radio_uid, self.model))
        self.bindings.set_binding(device_uid=self.radio_uid, vid_pid="373B:11D9",
                                  selected_model_id="atk_a9_ultimate", identity_basis="receiver_serial_hash")
        self.assertEqual(self.bindings.load_links(), {})
        self.assertEqual(self.bindings.get(self.radio_uid).selected_model_id, "atk_a9_ultimate")

    def test_dashboard_link_and_undo_keep_original_history_and_distinct_same_model(self):
        from dashboard import Dashboard
        from PySide6.QtWidgets import QMessageBox
        csv_path = self.root / "battery_samples.v2.csv"
        now = datetime.now().astimezone()
        unrelated = "373b:11e4:another-f1"
        with patch.object(store, "APP_DIR", self.root), \
             patch.object(store, "SAMPLES_V2_PATH", csv_path), \
             patch("dashboard.BINDINGS_PATH", self.bindings.path), \
             patch("dashboard.TaskbarBadge.start", return_value=False):
            for offset, (uid, role, percent, mv, mid) in enumerate((
                (self.radio_uid, "wireless_dongle", 55, 3960, self.model),
                (self.usb_uid, "wired_usb", 90, 4255, self.model),
                (self.usb_uid, "wired_usb", 85, 4200, self.model),
                (unrelated, "wired_usb", 20, 3750, self.model),
                (self.radio_uid, "wireless_dongle", 40, 3820, "other-model"),
                (self.radio_uid, "wireless_dongle", 80, 4160, self.model),
            )):
                sample = event(f"sample-{offset}")
                sample.update(device_uid=uid, model_id=mid, link_mode=role, percent=percent, voltage_mv=mv,
                              voltage_raw=mv, at=now - timedelta(minutes=30 - offset * 5))
                store.write_sample(sample)
            original = csv_path.read_bytes()
            window = Dashboard(start_worker=False)
            self.addCleanup(lambda: (window.tray.hide(), window._cleanup_badge(), window.deleteLater()))
            window.active_device_uid = self.usb_uid
            self.assertEqual(window.device_selector.count(), 3)
            with patch.object(window, "_choose_link_endpoint", side_effect=[self.usb_uid, self.radio_uid]), \
                 patch("dashboard.QMessageBox.question", return_value=QMessageBox.StandardButton.Yes):
                window._change_device_link()
            self.assertEqual(window.device_selector.count(), 2)
            self.assertEqual(window.device_selector.currentData(), self.usb_uid)
            self.assertEqual(window.btn_link_device.text(), "取消连接关联")
            rows = store.read_samples(device_link=self.link)
            self.assertEqual([r["query_id"] for r in rows], ["sample-0", "sample-1", "sample-2", "sample-5"])
            self.assertEqual({r["device_uid"] for r in rows}, {self.usb_uid, self.radio_uid})
            self.assertEqual(compute_cycle_metrics(rows).cycle_start, rows[0]["ts"])
            self.assertEqual(window.table.rowCount(), 4)
            for uid, role in ((self.radio_uid, "wireless_dongle"), (self.usb_uid, "wired_usb")):
                sample = event(f"live-{role}")
                sample.update(device_uid=uid, model_id=self.model, link_mode=role,
                              lut_profile_id="atk_f1_v2_ultimate_cycle1_v1", last_success=sample.copy())
                window.on_result(sample)
                self.assertEqual(window.device_selector.count(), 2)
                self.assertEqual(window.device_selector.currentData(), self.usb_uid)
                self.assertEqual(window.table.rowCount(), 4)
            with patch("dashboard.QMessageBox.question", return_value=QMessageBox.StandardButton.Yes):
                window._change_device_link()
            self.assertEqual(window.device_selector.count(), 3)
            self.assertEqual(window.table.rowCount(), 2)
            self.assertEqual(csv_path.read_bytes(), original)


class TransportTests(unittest.TestCase):
    def parse(self, response):
        return Nordic52Codec().parse_response(response)

    def test_valid_unknown_charge_and_voltage_semantics(self):
        for link in (0, 1, 255):
            status = self.parse(packet(link=link))
            self.assertTrue(status.packet_valid and status.percent_valid)
            self.assertEqual(status.percent,95)
            self.assertEqual(status.voltage_raw,4272)
            self.assertIsNone(status.charging)
            self.assertEqual(status.charging_state,'unknown')
            self.assertEqual(status.link_byte,link)

    def test_response_rejections(self):
        cases = []
        cases.append((packet()[:-1], 'invalid_length'))
        for offset, value, reason in ((0,9,'invalid_report_id'),(1,5,'invalid_command'),(16,0,'invalid_checksum')):
            p=packet();p[offset]=value;cases.append((p,reason))
        cases += [(packet(percent=101),'invalid_percent'),(None,'no_response')]
        for response, reason in cases:
            with self.subTest(reason=reason):
                status=self.parse(response)
                self.assertFalse(status.present)
                self.assertEqual(status.failure_reason,reason)

    def test_candidate_outlier_does_not_destroy_percent(self):
        status=self.parse(packet(voltage=65535))
        self.assertTrue(status.percent_valid)
        self.assertIsNone(status.voltage_mv)
        self.assertEqual(status.voltage_raw,65535)
        self.assertEqual(status.voltage_validation,'candidate_out_of_range')

    def fake_device(self, fail=None, response=None, short=False):
        class Device:
            closed=False
            reads=0
            writes=0
            def open_path(self,path):
                if fail=='open':raise OSError('injected open')
            def write(self,report):
                self.writes+=1
                if fail=='write':raise OSError('injected write')
                return 1 if short else len(report)
            def read(self,length,timeout_ms):
                self.reads+=1
                if fail=='read':raise OSError('injected read')
                if response is not None:return response
                time.sleep(timeout_ms/1000)
                return []
            def close(self):self.closed=True
        return Device()

    def test_transport_failures_close_handle(self):
        req=Nordic52Codec().build_request()
        for phase in ('open','write','read'):
            d=self.fake_device(fail=phase)
            tx=HidTransport(device_factory=lambda dev=d:dev)
            raw, err=tx.transact(b'fake', req, 17)
            self.assertIsNone(raw)
            self.assertEqual(err,phase+'_error')
            self.assertTrue(d.closed)

    def test_short_write_not_accepted(self):
        d=self.fake_device(short=True)
        tx=HidTransport(device_factory=lambda:d)
        raw, err=tx.transact(b'fake', Nordic52Codec().build_request(), 17)
        self.assertIsNone(raw)
        self.assertEqual(err,'short_write')
        self.assertEqual(d.reads,0)
        self.assertTrue(d.closed)

    def test_real_timeout_budget_with_simulated_no_response(self):
        d=self.fake_device()
        tx=HidTransport(device_factory=lambda:d)
        started=time.monotonic()
        raw, err=tx.transact(b'fake', Nordic52Codec().build_request(), 17)
        elapsed=time.monotonic()-started
        print(f'METRIC simulated_timeout_ms={elapsed*1000:.2f}')
        self.assertIsNone(raw)
        self.assertEqual(err,'timeout')
        self.assertGreaterEqual(elapsed,1.0)
        self.assertLess(elapsed,1.6)
        self.assertTrue(d.closed)

    def test_cancel_during_read_returns_promptly(self):
        d=self.fake_device()
        tx=HidTransport(device_factory=lambda:d)
        cancel=threading.Event()
        timer=threading.Timer(.16,cancel.set);timer.start()
        started=time.monotonic()
        raw, err=tx.transact(b'fake', Nordic52Codec().build_request(), 17, cancel_event=cancel)
        timer.join()
        elapsed=time.monotonic()-started
        print(f'METRIC simulated_cancel_ms={elapsed*1000:.2f}')
        self.assertIsNone(raw)
        self.assertEqual(err,'cancelled')
        self.assertLess(elapsed,.55)
        self.assertTrue(d.closed)

class QueryTests(unittest.TestCase):
    def query(self, enum, response=None):
        tmp=tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        store_b=BindingStore(Path(tmp.name)/'bindings.json')
        class Dev:
            def open_path(self,path):pass
            def write(self,report):return len(report)
            def read(self,length,timeout_ms):return response or packet()
            def close(self):pass
        return TargetQuery(
            enum,
            lambda:Dev(),
            lambda *a:nullcontext(),
            binding_store=store_b,
            legacy_history_probe=lambda:False,
        )('q','manual',threading.Event())

    def test_absence_and_enumeration_error_are_distinct(self):
        self.assertEqual(self.query(lambda:[])['receiver_visibility'],'absent')
        def fail():raise OSError('injected enumeration')
        e=self.query(fail)
        self.assertEqual(e['outcome'],'enumeration_error')
        self.assertEqual(e['receiver_visibility'],'unknown')

    def test_interface_missing_and_ambiguous_never_query(self):
        tmp=tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        store_b=BindingStore(Path(tmp.name)/'bindings.json')
        for devices,outcome in (([collection(interface_number=2)],'interface_not_found'),
                                ([collection(),collection(b'fake-b')],'ambiguous_interface')):
            factory=lambda:self.fail('must not send query')
            e=TargetQuery(lambda:devices,factory,lambda *a:nullcontext(),binding_store=store_b,legacy_history_probe=lambda:False)('q','auto',threading.Event())
            self.assertEqual(e['outcome'],outcome)
            self.assertTrue(e['receiver'])

    def test_unplug_or_reenumeration_drops_valid_old_response(self):
        for new,outcome in (([],'receiver_absent'),([collection(b'fake-b')],'device_changed')):
            enumerations=iter([[collection()],new])
            e=self.query(lambda:next(enumerations))
            self.assertEqual(e['outcome'],outcome)
            self.assertIsNone(e['percent'])

    def test_success_not_claimed_fresh_or_charging(self):
        e=self.query(lambda:[collection()])
        self.assertTrue(e['connected'])
        self.assertIsNone(e['charging'])
        self.assertEqual(e['charging_state'],'unknown')
        self.assertEqual(e['response_freshness'],'unverified')
        self.assertEqual(e['device_identity_basis'],'host_path_hash_not_stable')

class WorkerTests(unittest.TestCase):
    def launch(self, query, writer=None):
        results=[]
        w=BatteryWorker(query=query,writer=writer or (lambda e:None),event_writer=lambda e:None)
        w.result.connect(results.append,Qt.ConnectionType.DirectConnection)
        t=threading.Thread(target=w.run);t.start()
        self.addCleanup(lambda:(w.request_stop(),t.join(2)))
        return w,t,results

    def wait_for(self, condition, timeout=2):
        deadline=time.monotonic()+timeout
        while not condition() and time.monotonic()<deadline:time.sleep(.005)
        self.assertTrue(condition(),'condition timed out')

    def test_click_burst_during_auto_coalesces_into_one_followup(self):
        entered=threading.Event();release=threading.Event();calls=[];active=0;peak=0
        def query(q,mode,cancel):
            nonlocal active,peak
            active+=1;peak=max(peak,active);calls.append((q,mode));entered.set()
            if len(calls)==1:release.wait(1)
            active-=1
            return event(q,mode)
        saved=[];w,t,results=self.launch(query,saved.append)
        self.assertTrue(entered.wait(1))
        ids=[w.refresh() for _ in range(100)]
        self.assertEqual(len(set(ids)),1)
        release.set();self.wait_for(lambda:len(results)==2)
        self.assertEqual([m for _,m in calls],['auto','manual'])
        self.assertEqual(peak,1)
        self.assertEqual(len(saved),2)
        self.assertEqual(results[-1]['request_id'],ids[0])
        self.assertNotEqual(results[-1]['query_id'],ids[0])
        self.assertNotIn('last_success',results[-1]['last_success'])

    def test_resume_drops_late_result_and_replays_manual_token(self):
        entered=threading.Event();release=threading.Event();calls=[]
        def query(q,mode,cancel):
            calls.append(q)
            if len(calls)==1:
                entered.set();release.wait(1)
            return event(q,mode)
        w=BatteryWorker(query=query,writer=lambda e:None,event_writer=lambda e:None)
        token=w.refresh();results=[]
        w.result.connect(results.append,Qt.ConnectionType.DirectConnection)
        t=threading.Thread(target=w.run);t.start()
        self.addCleanup(lambda:(w.request_stop(),t.join(2)))
        self.assertTrue(entered.wait(1));w.resume();release.set()
        self.wait_for(lambda:len(results)==1)
        self.assertEqual(len(calls),2)
        self.assertEqual(results[0]['request_id'],token)
        self.assertNotEqual(calls[0],calls[1])

    def test_stop_discards_inflight_success(self):
        entered=threading.Event()
        def query(q,mode,cancel):
            entered.set();cancel.wait(1);return event(q,mode)
        saved=[];w,t,results=self.launch(query,saved.append)
        self.assertTrue(entered.wait(1));started=time.monotonic();w.request_stop();t.join(1)
        print(f'METRIC worker_stop_ms={(time.monotonic()-started)*1000:.2f}')
        self.assertFalse(t.is_alive());self.assertFalse(results);self.assertFalse(saved)

    def test_storage_failure_keeps_success_distinct(self):
        def fail(e):raise OSError('disk unavailable')
        w,t,results=self.launch(lambda q,m,c:event(q,m),fail)
        self.wait_for(lambda:bool(results))
        self.assertTrue(results[0]['connected'])
        self.assertEqual(results[0]['outcome'],'success')
        self.assertIn('disk unavailable',results[0]['storage_error'])

    def test_failure_never_written_as_sample_and_backoff(self):
        saved=[];w,t,results=self.launch(lambda q,m,c:event(q,m,False),saved.append)
        self.wait_for(lambda:bool(results))
        self.assertFalse(saved)
        self.assertEqual([w.failure_delay(i,'timeout') for i in range(1,6)],[15,60,300,300,300])
        self.assertEqual(w.failure_delay(5,'receiver_absent'),30)

    def test_slow_storage_does_not_block_stop_request(self):
        entered=threading.Event();release=threading.Event()
        def writer(e):entered.set();release.wait(1)
        w,t,results=self.launch(lambda q,m,c:event(q,m),writer)
        self.assertTrue(entered.wait(1))
        started=time.monotonic();w.request_stop();elapsed=time.monotonic()-started
        release.set();t.join(1)
        self.assertLess(elapsed,.1);self.assertFalse(results)

    def test_failure_then_recovery_tracks_provenance(self):
        calls=[]
        def query(q,m,c):
            calls.append(q);return event(q,m,len(calls)>1)
        saved=[];w,t,results=self.launch(query,saved.append)
        self.wait_for(lambda:len(results)==1);w.refresh()
        self.wait_for(lambda:len(results)==2)
        self.assertTrue(results[1]['recovered'])
        self.assertEqual(results[1]['failures_before'],1)
        self.assertEqual(len(saved),1)

    def test_diagnostic_failure_is_separate_from_sample_storage(self):
        results=[];saved=[]
        def fail(e):raise PermissionError('diagnostic denied')
        w=BatteryWorker(query=lambda q,m,c:event(q,m),writer=saved.append,event_writer=fail)
        w.result.connect(results.append,Qt.ConnectionType.DirectConnection)
        t=threading.Thread(target=w.run);t.start()
        self.addCleanup(lambda:(w.request_stop(),t.join(2)))
        self.wait_for(lambda:bool(results))
        self.assertEqual(len(saved),1)
        self.assertIn('diagnostic denied',results[0]['diagnostic_error'])
        self.assertIsNone(results[0]['storage_error'])

    def test_native_qthread_queued_delivery(self):
        results=[]
        w=BatteryWorker(query=lambda q,m,c:event(q,m),writer=lambda e:None,event_writer=lambda e:None)
        w.result.connect(results.append)
        w.start()
        try:
            deadline=time.monotonic()+1
            while not results and time.monotonic()<deadline:
                APP.processEvents();time.sleep(.005)
            self.assertEqual(len(results),1)
        finally:
            self.assertTrue(w.finish())

class StorageTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory(dir=TEST_ROOT);self.addCleanup(self.tmp.cleanup)
        root=Path(self.tmp.name)
        self.patches=[]
        for name,path in dict(APP_DIR=root,HISTORY_PATH=root/'v02.csv',V01_HISTORY=root/'v01.csv',
                              SAMPLES_PATH=root/'battery_samples.v1.csv',
                              SAMPLES_V2_PATH=root/'battery_samples.v2.csv',
                              EVENTS_PATH=root/'events.jsonl').items():
            p=patch.object(store,name,path);p.start();self.addCleanup(p.stop)

    def legacy(self,path,naive=False):
        at=datetime.now().astimezone()
        if naive:at=at.replace(tzinfo=None)
        path.write_text('timestamp_local,model,percent_reported,voltage_mv,charging\n'+f'{at.isoformat()},target,85,4272,0\n',encoding='utf-8-sig')

    def test_new_schema_and_legacy_unchanged(self):
        self.legacy(store.V01_HISTORY,True);self.legacy(store.HISTORY_PATH)
        before={p:p.read_bytes() for p in (store.V01_HISTORY,store.HISTORY_PATH)}
        e=event();store.write_sample(e);store.write_sample(event('test-2','manual'))
        rows=store.read_samples(limit=None)
        self.assertEqual(len(rows),4)
        self.assertTrue(all(r['charging'] is None for r in rows))
        self.assertTrue(any(r['timezone_status'].startswith('unknown') for r in rows))
        self.assertEqual(before,{p:p.read_bytes() for p in before})
        self.assertEqual(len({r['query_id'] for r in rows if r['query_id']}),2)

    def test_refuse_unknown_schema_and_truncated_tail_unchanged(self):
        for raw in ('wrong,header\n1,2\n',','.join(store.HEADER_V2)+'\n1,incomplete'):
            store.SAMPLES_V2_PATH.write_text(raw,encoding='utf-8')
            before=store.SAMPLES_V2_PATH.read_bytes()
            with self.assertRaises(ValueError):store.write_sample(event())
            self.assertEqual(store.SAMPLES_V2_PATH.read_bytes(),before)

    def test_bad_row_and_outlier_preserve_raw(self):
        e=event();e.update(voltage_raw=65535,voltage_mv=None,voltage_validation='candidate_out_of_range')
        store.write_sample(e)
        with store.SAMPLES_V2_PATH.open('a',encoding='utf-8') as f:f.write('1,incomplete\n')
        rows=store.read_samples()
        self.assertEqual(len(rows),1);self.assertEqual(rows[0]['voltage_raw'],65535)
        self.assertIsNone(rows[0]['mv']);self.assertTrue(store.READ_WARNINGS)

    def test_failed_sample_refused(self):
        with self.assertRaises(ValueError):store.write_sample(event(success=False))
        self.assertFalse(store.SAMPLES_V2_PATH.exists())

    def test_query_diagnostic_has_ids_and_unknown_charge(self):
        e=event();store.write_query_event(e)
        r=json.loads(store.EVENTS_PATH.read_text(encoding='utf-8'))
        self.assertEqual(r['query_id'],'test-1');self.assertIsNone(r['charging'])
        self.assertNotIn('last_success',r)

    def test_diagnostic_rotation(self):
        e=event();e['error']='x'*550000
        store.write_query_event(e);store.write_query_event(e)
        self.assertTrue(Path(str(store.EVENTS_PATH)+'.1').is_file())
        for p in store.APP_DIR.glob('events.jsonl*'):
            self.assertLess(p.stat().st_size,1_000_000)

class ResearchAndUiTests(unittest.TestCase):
    def test_real_windows_single_instance_mutex(self):
        from dashboard import singleton
        name='Local\\ATK_Battery_test_'+uuid.uuid4().hex
        lock=singleton(name)
        self.assertIsNotNone(lock)
        try:self.assertIsNone(singleton(name))
        finally:lock[0].CloseHandle(lock[1])

    def test_real_device_mutex_excludes_other_thread(self):
        from atk_query import device_guard
        outcomes=[]
        def contender():
            try:
                with device_guard():outcomes.append('acquired')
            except BlockingIOError:outcomes.append('busy')
        with device_guard():
            t=threading.Thread(target=contender);t.start();t.join(1)
            self.assertEqual(outcomes,['busy'])

    def test_flags_do_not_mutate_readings_and_unknown_charge_supported(self):
        at=datetime.now().astimezone()
        rows=[dict(ts=at,percent=85,mv=4272,source='V0.1'),
              dict(ts=at+timedelta(minutes=5),percent=95,mv=4272,source='V0.1')]
        before=repr(rows);flags=analyze(rows)
        self.assertIn('unknown',flags[0]['message']);self.assertEqual(repr(rows),before)
        self.assertFalse(chart_break(rows[0],rows[1]))
        rows[1]['ts']=at+timedelta(minutes=20)
        self.assertTrue(chart_break(rows[0],rows[1]))

    def test_drop_recovery_plateau_and_device_boundaries(self):
        at=datetime.now().astimezone()
        a=dict(ts=at,percent=95,mv=4272,source='V0.2.1',device_id='a')
        b=dict(ts=at+timedelta(minutes=5),percent=80,mv=4267,source='V0.2.1',device_id='a',recovered=True)
        # V0.3: recovered=True within <=450s does not break the chart line.
        self.assertFalse(chart_break(a,b))
        labels=';'.join(analyze([a,b])[0]['labels'])
        self.assertIn('短时',labels);self.assertIn('恢复',labels)
        b_gap=dict(b,ts=at+timedelta(minutes=10))
        self.assertTrue(chart_break(a,b_gap))
        b_dev=dict(b,device_id='b')
        self.assertFalse(analyze([a,b_dev]));self.assertTrue(chart_break(a,b_dev))
        # Plateau only fires within a continuous segment (dt<=450s steps), never across a 35-min gap.
        gap_only=[a,dict(ts=at+timedelta(minutes=35),percent=95,mv=4200,source='V0.2.1',device_id='a')]
        self.assertEqual(analyze(gap_only),[])
        cont=[dict(ts=at+timedelta(minutes=5*i),percent=95,mv=4272-4*i,source='V0.2.1',device_id='a') for i in range(8)]
        self.assertIn('平台期',analyze(cont)[0]['labels'][0])

    def test_read_samples_over_2000_rows_and_time_filter(self):
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root=Path(tmp)
            with patch.object(store,'APP_DIR',root), patch.object(store,'HISTORY_PATH',root/'v02.csv'), patch.object(store,'V01_HISTORY',root/'v01.csv'), patch.object(store,'SAMPLES_PATH',root/'battery_samples.v1.csv'):
                now=datetime.now().astimezone()
                with store.SAMPLES_PATH.open('w',encoding='utf-8-sig',newline='') as f:
                    w=csv.writer(f);w.writerow(store.HEADER)
                    for i in range(2500):
                        # Spread 2500 rows across 40 days
                        ts=(now-timedelta(minutes=23*i)).isoformat(timespec='milliseconds')
                        w.writerow([1,f'q-{i}','',ts,ts,ts,'ATK F1 V2 Ultimate (8K)','dev-1','receiver_serial_hash',80,1,1,4200,4200,'candidate_in_range','unknown',2,0,'auto',0,0,140.0,'unverified','0.3'])
                all_rows=store.read_samples()
                self.assertEqual(len(all_rows),2500)
                rows_30d=store.read_samples(hours=30*24)
                rows_7d=store.read_samples(hours=7*24)
                self.assertGreater(len(rows_30d),len(rows_7d))
                self.assertLess(len(rows_30d),len(all_rows))

    def test_research_v03_thresholds_and_cross_gap_distinction(self):
        at=datetime.now().astimezone()
        # 5% single-step fluctuation within continuous segment should not trigger rise/comparable/recovered alerts.
        r0=dict(ts=at,percent=75,mv=4150,source='V0.2.1',device_id='a',recovered=False)
        r1=dict(ts=at+timedelta(minutes=5),percent=80,mv=4150,source='V0.2.1',device_id='a',recovered=True)
        self.assertEqual(analyze([r0,r1]),[])
        # Cross-gap +10% or -5% should not alert, while cross-gap >=15% flags major rise.
        g_small=dict(ts=at+timedelta(minutes=20),percent=85,mv=4155,source='V0.2.1',device_id='a',recovered=True)
        self.assertEqual(analyze([r0,g_small]),[])
        g_big=dict(ts=at+timedelta(minutes=20),percent=90,mv=4250,source='V0.2.1',device_id='a',recovered=True)
        fl=analyze([r0,g_big])
        self.assertEqual(len(fl),1)
        self.assertIn('断线后报告电量显著回升',fl[0]['labels'][0])
        # comparable_mv=20 boundary
        c_hit=dict(ts=at+timedelta(minutes=5),percent=65,mv=4130,source='V0.2.1',device_id='a',recovered=False)
        self.assertIn('相近候选电压对应不同百分比',analyze([r0,c_hit])[0]['labels'])
        c_miss=dict(ts=at+timedelta(minutes=5),percent=65,mv=4129,source='V0.2.1',device_id='a',recovered=False)
        self.assertNotIn('相近候选电压对应不同百分比',analyze([r0,c_miss])[0]['labels'])

    def test_wm_devicechange_4s_debounce_and_power_1s_debounce(self):
        from dashboard import Dashboard
        class DummyWorker:
            def __init__(self): self.resumes=0
            def resume(self): self.resumes+=1
        with patch('dashboard.read_samples',return_value=[]):
            window=Dashboard(start_worker=False)
            self.addCleanup(lambda:(window.tray.hide(),window.deleteLater()))
            window.worker=DummyWorker()
            self.assertTrue(window.handle_native_event(0x0219,7,now=10.0))
            self.assertFalse(window.handle_native_event(0x0219,7,now=11.5))
            self.assertFalse(window.handle_native_event(0x0219,7,now=13.9))
            self.assertTrue(window.handle_native_event(0x0219,7,now=14.1))
            self.assertEqual(window.worker.resumes,2)
            # Power resume keeps 1s debounce independent of device change burst
            self.assertTrue(window.handle_native_event(0x0218,7,now=14.5))
            self.assertFalse(window.handle_native_event(0x0218,7,now=15.0))
            self.assertTrue(window.handle_native_event(0x0218,7,now=15.6))
            self.assertEqual(window.worker.resumes,4)

    def test_history_period_defaults_and_chart_render_large_dataset(self):
        from dashboard import Dashboard
        from PySide6.QtCore import QPointF, Qt as QtCoreQt
        from PySide6.QtGui import QMouseEvent
        with patch('dashboard.read_samples',return_value=[]):
            window=Dashboard(start_worker=False)
            self.addCleanup(lambda:(window.tray.hide(),window.deleteLater()))
            labels=[window.history_period.itemText(i) for i in range(window.history_period.count())]
            self.assertIn('最近 7 天',labels)
            self.assertIn('最近 30 天',labels)
            self.assertIn('全部记录',labels)
            self.assertEqual(window.history_period.currentText(),'最近 30 天')
            self.assertEqual(window.history_period.currentData(),30*24)
            # Render 5,000 rows in TrendChart and verify hover tooltip lookup does not crash
            now=datetime.now().astimezone()
            big_rows=[dict(ts=now-timedelta(minutes=5*(5000-i)),percent=50+(i%50),mv=3900+(i%300),source='V0.2.1',recovered=(i%100==0),query_mode='auto') for i in range(5000)]
            window.history_chart.resize(800,260)
            window.history_chart.set_data(big_rows,'percent')
            pm=window.history_chart.grab()
            self.assertFalse(pm.isNull())
            self.assertTrue(window.history_chart._plot_points)
            pt=window.history_chart._plot_points[0][0]
            ev=QMouseEvent(QMouseEvent.Type.MouseMove,pt,pt,QtCoreQt.MouseButton.NoButton,QtCoreQt.MouseButton.NoButton,QtCoreQt.KeyboardModifier.NoModifier)
            window.history_chart.mouseMoveEvent(ev)

    def test_export_cannot_overwrite_original_history(self):
        import dashboard
        with patch('dashboard.read_samples',return_value=[]):
            window=dashboard.Dashboard(start_worker=False)
            try:
                with patch('dashboard.read_samples',return_value=[{'percent':95}]), patch.object(dashboard.QFileDialog,'getSaveFileName',return_value=(str(dashboard.SAMPLES_PATH),'')), patch.object(dashboard.QMessageBox,'warning') as warning:
                    window.export_csv();warning.assert_called_once()
            finally:window.tray.hide();window.deleteLater()

    def test_ui_history_age_and_storage_failure_feedback(self):
        from dashboard import Dashboard
        with patch('dashboard.read_samples',return_value=[]):
            window=Dashboard(start_worker=False)
            self.addCleanup(lambda:(window.tray.hide(),window.deleteLater()))
            e=event();e['last_success']={k:e[k] for k in ('at','percent','voltage_mv')}
            e.update(storage_error='disk unavailable',consecutive_failures=0)
            window.on_result(e)
            self.assertIn('存储失败',window.storage_status.text())
            failed=event('test-2',success=False);failed['last_success']=e['last_success']
            window.on_result(failed)
            self.assertEqual(window.main_pct.text(),'92%')
            self.assertIn('95%',window.main_pct_sub.text())
            self.assertIn('4272',window.main_voltage_sub.text())
            self.assertIn('电压估算 92%',window.tray.toolTip())
            self.assertIn('固件原报 95%',window.tray.toolTip())
            self.assertIn('历史读数',window.main_hint.text())
            self.assertIn('距今',window.main_hint.text())
            self.assertIn('未收到回复',window.refresh_status.text())
            window.pending_query_id='request-A';window.manual_pending=True
            failed.update(manual=True,query_id='query-X',request_id='request-A')
            window.on_result(failed)
            self.assertFalse(window.manual_pending)
            self.assertTrue(window.refresh_button.isEnabled())

class VoltageSocTests(unittest.TestCase):
    def test_charge_rise_held_across_handover_until_full_and_cycle_starts_once(self):
        from voltage_soc import ATK_F1_V2_ULTIMATE_PROFILE, create_estimator, estimate_series

        now = datetime.now().astimezone()
        readings = [
            (0, 40, 3840, 0, "radio"), (5, 65, 3995, 1, "radio"),
            (10, 70, 4081, 1, "usb"), (48, 95, 4358, 1, "usb"),
            (53, 100, 4299, 1, "usb"), (58, 100, 4344, 1, "usb"),
            (63, 100, 4331, 0, "radio"), (64, 95, 4358, 1, "usb"), (69, 100, 4340, 1, "usb"),
        ]
        rows = [dict(ts=now + timedelta(minutes=t), percent=pct, mv=mv, link_byte=link,
                     device_uid=uid, profile_uid="mouse") for t, pct, mv, link, uid in readings]
        history, _ = estimate_series(rows)
        live = create_estimator(ATK_F1_V2_ULTIMATE_PROFILE.profile_id)
        estimates = [live.step(r["mv"], percent_reported=r["percent"], link_byte=r["link_byte"], at=r["ts"])
                     for r in rows]
        self.assertEqual([r["display_percent"] for r in history], [41, 41, 41, 41, 41, 100, 100, 99, 100])
        self.assertEqual([r["display_percent"] for r in history], [estimate.percent_est for estimate in estimates])
        self.assertEqual([r["charge_held"] for r in history], [False, True, True, True, True, False, False, False, False])
        self.assertEqual([(r["percent"], r["mv"]) for r in history], [(r["percent"], r["mv"]) for r in rows])
        self.assertEqual(compute_cycle_metrics(history[:5]).cycle_start, rows[0]["ts"])
        for cutoff in range(6, len(rows) + 1):
            self.assertEqual(compute_cycle_metrics(history[:cutoff]).cycle_start, rows[5]["ts"])

    def test_partial_charge_requires_settling_and_a_retained_gain(self):
        from voltage_soc import estimate_series

        now = datetime.now().astimezone()
        for settled_mv, settled_percent, starts_cycle in [(3990, 59, False), (4110, 73, True)]:
            with self.subTest(settled_mv=settled_mv):
                readings = [
                    (0, 65, 3981, 0), (1, 75, 4095, 1), (8, 80, 4176, 1),
                    (8.25, 70, 4058, 0), (9, 75, 4105, 1), (10, 70, 4058, 0),
                    (11, 75, None, 0), (20, 72, settled_mv, 0), (20.1, 72, settled_mv, 0),
                    (25, 72, settled_mv, 0),
                ]
                rows = [dict(ts=now + timedelta(minutes=t), percent=pct, mv=mv, link_byte=link)
                        for t, pct, mv, link in readings]
                history, _ = estimate_series(rows)
                self.assertEqual([r["display_percent"] for r in history[:-1]], [58] * 9)
                self.assertIsNone(history[6]["mv"])
                self.assertFalse(history[-1]["charge_held"])
                self.assertEqual(history[-1]["display_percent"], settled_percent)
                self.assertEqual(compute_cycle_metrics(history[:-1]).cycle_start, now)
                expected_start = rows[-1]["ts"] if starts_cycle else now
                self.assertEqual(compute_cycle_metrics(history).cycle_start, expected_start)

    def test_dashboard_restores_held_estimate_from_paired_history(self):
        from dashboard import Dashboard
        from voltage_soc import ATK_F1_V2_ULTIMATE_PROFILE

        now = datetime.now().astimezone()
        profile = ATK_F1_V2_ULTIMATE_PROFILE
        link = DeviceLink("usb-test", profile.model_id, "radio-test", profile.model_id)
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root = Path(tmp)
            bindings_path = root / "bindings.json"
            samples_path = root / "battery_samples.v2.csv"
            BindingStore(bindings_path).set_link(link)
            with patch.object(store, "APP_DIR", root), patch.object(store, "SAMPLES_V2_PATH", samples_path), \
                 patch("dashboard.BINDINGS_PATH", bindings_path), patch("dashboard.TaskbarBadge.start", return_value=False):
                samples = []
                for i, (uid, pct, mv, link_byte) in enumerate([
                    (link.wireless_uid, 25, 3750, 0), (link.wireless_uid, 55, 3895, 1),
                    (link.wired_uid, 65, 4040, 1), (link.wired_uid, 100, 4344, 1),
                ]):
                    sample = event(f"charge-{i}")
                    at = now + timedelta(minutes=5 * i)
                    sample.update(at=at, completed_at=at, device_uid=uid, model_id=profile.model_id,
                                  lut_profile_id=profile.profile_id, percent=pct, voltage_mv=mv, voltage_raw=mv,
                                  link_mode="wired_usb" if uid == link.wired_uid else "wireless_dongle",
                                  link_byte=link_byte)
                    sample["last_success"] = sample.copy()
                    samples.append(sample)
                for sample in samples[:3]:
                    store.write_sample(sample)
                window = Dashboard(start_worker=False)
                self.addCleanup(lambda: (window.tray.hide(), window._cleanup_badge(), window.deleteLater()))
                window.alert_enabled.setChecked(True)
                window.threshold.setValue(30)
                original = samples_path.read_bytes()
                with patch.object(window, "_show_low_battery_notice") as alert:
                    window.on_result(samples[2])
                    alert.assert_not_called()
                self.assertEqual(samples_path.read_bytes(), original)
                self.assertEqual(window.device_selector.count(), 1)
                self.assertEqual(window.main_pct.text(), "20%")
                self.assertEqual(window.main_voltage.text(), "4.040 V")
                self.assertIn("估算暂缓", window.tray.toolTip())
                store.write_sample(samples[3])
                window.on_result(samples[3])
                self.assertEqual(window.main_pct.text(), "100%")
                self.assertEqual(window._last_cycle_metrics.cycle_start.timestamp(),
                                 int(samples[3]["at"].timestamp() * 1000) / 1000)

    def test_full_endpoint_live_and_history(self):
        from voltage_soc import ATK_F1_V2_ULTIMATE_PROFILE, create_estimator, estimate_series
        profile_id = ATK_F1_V2_ULTIMATE_PROFILE.profile_id
        samples = [
            (4308, 95, 1), (4340, 95, 1), (4358, 95, 1),
            (4317, 100, 0), (4313, 100, 0),
            (4276, 95, 0), (4276, 95, 0),
        ]
        rows = [dict(mv=mv, percent=pct, link_byte=link) for mv, pct, link in samples]
        history, _ = estimate_series(rows, lut_profile_id=profile_id)
        expected = [96, 99, 99, 100, 100, 97, 92]
        self.assertEqual([r["display_percent"] for r in history], expected)
        live = create_estimator(profile_id)
        results = [live.step(mv, percent_reported=pct, link_byte=link) for mv, pct, link in samples]
        self.assertEqual([s.percent_est for s in results], expected)
        self.assertTrue(results[3].sag_pending)
        self.assertTrue(results[5].sag_pending)
        # Firmware alone cannot promote a lower voltage, including a pending sag.
        fresh = create_estimator(profile_id)
        self.assertEqual(fresh.step(4299, percent_reported=100).percent_est, 95)
        self.assertEqual(fresh.step(4358, percent_reported=95).percent_est, 99)
        self.assertEqual(fresh.step(4276, percent_reported=100).percent_est, 99)
        self.assertIsNone(fresh.step(None, percent_reported=100).percent_est)
        # Uncalibrated devices retain their firmware gauge even with high voltage.
        uncalibrated, _ = estimate_series(rows, lut_profile_id=None)
        self.assertEqual([r["display_percent"] for r in uncalibrated], [r["percent"] for r in rows])

    def test_full_endpoint_voltage_margin(self):
        from voltage_soc import ATK_F1_V2_ULTIMATE_PROFILE, create_estimator, estimate_series
        profile_id = ATK_F1_V2_ULTIMATE_PROFILE.profile_id
        for mv, reported, expected in [(4308, 100, 100), (4308, 95, 96), (4300, 100, 100), (4299, 100, 95)]:
            with self.subTest(mv=mv, reported=reported):
                live = create_estimator(profile_id)
                self.assertEqual(live.step(mv, percent_reported=reported).percent_est, expected)
                history, _ = estimate_series([dict(mv=mv, percent=reported)], lut_profile_id=profile_id)
                self.assertEqual(history[0]["display_percent"], expected)
        # A small rebound above the threshold still needs the filtered voltage to qualify.
        live = create_estimator(profile_id)
        live.step(4299, percent_reported=100)
        self.assertEqual(live.step(4308, percent_reported=100).percent_est, 95)

    def test_lut_boundaries_and_interpolation(self):
        from voltage_soc import lut_mv_to_soc, LOW_EXTRAPOLATION_MV
        self.assertEqual(lut_mv_to_soc(4400),100.0)
        self.assertEqual(lut_mv_to_soc(4340),100.0)
        self.assertEqual(lut_mv_to_soc(3500),0.0)
        self.assertEqual(lut_mv_to_soc(3300),0.0)
        self.assertAlmostEqual(lut_mv_to_soc(4320),97.5,places=3)
        self.assertAlmostEqual(lut_mv_to_soc(3722),12.0,places=3)
        self.assertTrue(3700 < LOW_EXTRAPOLATION_MV)

    def test_sag_gate_spike_rejection_and_two_frame_confirmation(self):
        from voltage_soc import VoltageSocEstimator
        est=VoltageSocEstimator()
        r0=est.step(3981,link_byte=0)
        self.assertEqual(r0.percent_est,58)
        self.assertFalse(r0.sag_pending)
        # Single-frame -104 mV sag -> 0% leakage, sag_pending=True
        r_sag=est.step(3877,link_byte=0)
        self.assertEqual(r_sag.percent_est,58)
        self.assertEqual(r_sag.v_est_mv,3981.0)
        self.assertTrue(r_sag.sag_pending)
        # Next frame rebounds -> spike discarded
        r_reb=est.step(3981,link_byte=0)
        self.assertEqual(r_reb.percent_est,58)
        self.assertFalse(r_reb.sag_pending)
        # Two consecutive low frames (-68 mV offline drop) -> confirmed on frame 2
        est2=VoltageSocEstimator()
        self.assertEqual(est2.step(4167,link_byte=0).percent_est,80)
        f1=est2.step(4099,link_byte=0)
        self.assertEqual(f1.percent_est,80)
        self.assertTrue(f1.sag_pending)
        f2=est2.step(4099,link_byte=0)
        self.assertEqual(f2.percent_est,72)
        self.assertFalse(f2.sag_pending)

    def test_monotone_hold_fast_unlock_and_extrapolated_low(self):
        from voltage_soc import VoltageSocEstimator
        est=VoltageSocEstimator()
        self.assertEqual(est.step(3940,link_byte=0).percent_est,54)
        # 1-3 LSB positive noise (+5 mV / +9 mV) should not bounce upward
        self.assertEqual(est.step(3949,link_byte=0).v_est_mv,3940.0)
        # Sustained 2-frame >= +15 mV unlock
        u1=est.step(3956,link_byte=0)
        self.assertEqual(u1.v_est_mv,3940.0)
        u2=est.step(3960,link_byte=0)
        self.assertEqual(u2.v_est_mv,3960.0)
        # Single-frame >= +25 mV fast unlock
        u3=est.step(3990,link_byte=0)
        self.assertEqual(u3.v_est_mv,3990.0)
        # Charging link_byte=1 unlocks immediately even on small steps
        est.step(3990,link_byte=0)
        c1=est.step(3995,link_byte=1)
        self.assertEqual(c1.v_est_mv,3995.0)
        # Low-voltage extrapolation flag (< 3722 mV)
        low_est=VoltageSocEstimator()
        low_res=low_est.step(3690,link_byte=0)
        self.assertTrue(low_res.extrapolated_low)
        self.assertLess(low_res.percent_est,12)

    def test_missing_voltage_fallback_and_restart_replay_consistency(self):
        from voltage_soc import VoltageSocEstimator, estimate_series
        now=datetime.now().astimezone()
        rows=[
            dict(ts=now,percent=85,mv=None,source='V0.1',link_byte=None),
            dict(ts=now+timedelta(minutes=5),percent=80,mv=4167,source='V0.2.1',link_byte=0),
            dict(ts=now+timedelta(minutes=10),percent=80,mv=None,source='V0.2.1',link_byte=0),
            dict(ts=now+timedelta(minutes=15),percent=75,mv=4158,source='V0.2.1',link_byte=0),
            dict(ts=now+timedelta(minutes=20),percent=75,mv=4163,source='V0.2.1',link_byte=0),
        ]
        full_enriched, _ = estimate_series(rows)
        self.assertTrue(full_enriched[0]['fallback_used'])
        self.assertIsNone(full_enriched[0]['percent_est'])
        self.assertEqual(full_enriched[0]['display_percent'],85)
        self.assertEqual(full_enriched[1]['percent_est'],80)
        self.assertTrue(full_enriched[2]['fallback_used'])
        self.assertEqual(full_enriched[2]['display_percent'],80)
        # Split replay rows[:3] then step rows[3:] must match full replay identically
        part_enriched, part_est = estimate_series(rows[:3])
        tail_res=[part_est.step(r['mv'],link_byte=r['link_byte']) for r in rows[3:]]
        self.assertEqual([r['percent_est'] for r in full_enriched[3:]],[x.percent_est for x in tail_res])
        self.assertEqual([r['v_est_mv'] for r in full_enriched[3:]],[x.v_est_mv for x in tail_res])

    def test_v04_ui_fallback_overlay_table_and_dynamic_icon(self):
        from dashboard import Dashboard, make_icon
        now=datetime.now().astimezone()
        sample_rows=[
            dict(ts=now-timedelta(minutes=5),percent=80,mv=None,source='V0.1',recovered=False,query_mode='auto',query_id='q1',link_byte=None),
            dict(ts=now,percent=75,mv=4140,source='V0.2.1',recovered=True,query_mode='auto',query_id='q2',link_byte=0),
        ]
        with patch('dashboard.read_samples',return_value=sample_rows):
            window=Dashboard(start_worker=False)
            self.addCleanup(lambda:(window.tray.hide(),window.deleteLater()))
            self.assertEqual(window.table.columnCount(),5)
            self.assertEqual(window.table.horizontalHeaderItem(1).text(),'电压估算')
            self.assertEqual(window.table.horizontalHeaderItem(2).text(),'固件原报')
            self.assertTrue(window.show_fw_overlay.isChecked())
            window.show_fw_overlay.setChecked(False)
            APP.processEvents()
            self.assertFalse(window.history_chart.show_firmware)
        # Missing voltage event falls back cleanly to firmware percent
        with patch('dashboard.read_samples',return_value=[]):
            w2=Dashboard(start_worker=False)
            self.addCleanup(lambda:(w2.tray.hide(),w2.deleteLater()))
            ev=event();ev['voltage_mv']=None;ev['percent']=65
            ev['last_success']=dict(at=now,percent=65,voltage_mv=None)
            w2.on_result(ev)
            self.assertEqual(w2.main_pct.text(),'65%')
            self.assertIn('回退',w2.main_pct_title.text())
        self.assertFalse(make_icon(58).isNull())
        self.assertFalse(make_icon(15,stale=True).isNull())

class TaskbarBadgeTests(unittest.TestCase):
    def test_badge_style_themes_low_stale_and_nodata(self):
        from taskbar_badge import resolve_badge_style
        s_light=resolve_badge_style(45,stale=False,light_theme=True,hovered=False)
        self.assertEqual(s_light.text,'45%')
        self.assertEqual(s_light.fg_color.alpha(),255)
        self.assertEqual(s_light.outline_color.name().lower(),'#1e1e24')
        self.assertEqual(s_light.fill_color.name().lower(),'#7c64b8')
        self.assertEqual(s_light.wheel_color,s_light.outline_color)
        self.assertEqual(s_light.bg_color.alpha(),1)

        s_full_light=resolve_badge_style(100,stale=False,light_theme=True,hovered=False)
        self.assertEqual(s_full_light.wheel_color.name().lower(),'#ffffff')

        s_dark=resolve_badge_style(45,stale=False,light_theme=False,hovered=True)
        self.assertEqual(s_dark.fg_color.alpha(),255)
        self.assertEqual(s_dark.outline_color.name().lower(),'#f3f4f6')
        self.assertEqual(s_dark.fill_color.name().lower(),'#a68ee6')
        self.assertGreater(s_dark.bg_color.alpha(),1)

        s_full_dark=resolve_badge_style(100,stale=False,light_theme=False,hovered=False)
        self.assertEqual(s_full_dark.wheel_color.name().lower(),'#1e1e24')

        s_low=resolve_badge_style(16,stale=False,light_theme=True,hovered=False)
        self.assertTrue(s_low.low_battery)
        self.assertEqual(s_low.fill_color.name().lower(),'#d66853')
        self.assertEqual(s_low.fg_color.name().lower(),'#c45545')

        s_custom_thresh=resolve_badge_style(28,stale=False,light_theme=False,hovered=False,low_threshold=30)
        self.assertTrue(s_custom_thresh.low_battery)
        self.assertEqual(s_custom_thresh.fg_color.name().lower(),'#f28b76')

        s_stale=resolve_badge_style(45,stale=True,light_theme=True,hovered=False)
        self.assertTrue(s_stale.stale)
        self.assertEqual(s_stale.fg_color.name().lower(),'#867e96')
        self.assertTrue(150 <= s_stale.fg_color.alpha() <= 175)

        s_none=resolve_badge_style(None,stale=False,light_theme=False,hovered=False)
        self.assertEqual(s_none.text,'--%')
        self.assertTrue(s_none.stale)
        self.assertEqual(s_none.fg_color.name().lower(),'#9a93a8')
        self.assertTrue(150 <= s_none.fg_color.alpha() <= 175)

    def test_render_badge_image_125_dpi_and_nodata(self):
        from PySide6.QtGui import QImage
        from taskbar_badge import render_badge_image
        cases = (
            (45, False, True, False, 120),
            (100, False, True, False, 120),
            (16, False, True, False, 120),
            (45, True, True, False, 120),
            (None, True, True, False, 96),
            (45, False, False, False, 120),
            (100, False, False, True, 120),
            (16, False, False, False, 120),
            (45, True, False, False, 120),
            (None, True, False, False, 96),
        )
        for pct, stale, light, hovered, dpi in cases:
            img=render_badge_image(pct,stale=stale,light_theme=light,hovered=hovered,dpi=dpi)
            self.assertEqual(img.format(),QImage.Format.Format_ARGB32_Premultiplied)
            self.assertGreater(img.width(),44)
            self.assertGreater(img.height(),24)
            # Hit-pad invariant: full canvas corners + center MUST retain alpha >= 1 even when stale
            for cx, cy in (
                (0, 0),
                (img.width() - 1, 0),
                (0, img.height() - 1),
                (img.width() - 1, img.height() - 1),
                (img.width() // 2, img.height() // 2),
            ):
                self.assertGreaterEqual(img.pixelColor(cx, cy).alpha(), 1, f'Transparent corner ({cx},{cy}) for {(pct,stale,light)}')
            # Foreground icon/text/liquid-fill must contain visible pixels
            has_fg=any(
                img.pixelColor(x,y).alpha() >= 100
                for x in range(0,img.width(),2)
                for y in range(0,img.height(),2)
            )
            self.assertTrue(has_fg)

    def test_compute_badge_rect_win11_26h2_and_overlap_guard(self):
        from taskbar_badge import compute_badge_rect
        tray=(0,1380,2560,1440)
        notify=(2200,1380,2560,1440)
        rebar=(1143,1380,1308,1440)
        r=compute_badge_rect(tray,notify,rebar,88,44,dpi=120)
        self.assertIsNotNone(r)
        x,y,w,h=r
        self.assertEqual((w,h),(88,44))
        self.assertEqual(y,1388)  # vertically centered in 60px bar
        self.assertEqual(x+w,2200-6)  # 6px gap at 125% DPI left of TrayNotifyWnd
        # Overlap guard: rebar right very close to notify left -> returns None
        crowded=compute_badge_rect(tray,notify,(1143,1380,2150,1440),88,44,dpi=120)
        self.assertIsNone(crowded)
        # Auto-hidden taskbar (height 2px) -> returns None
        self.assertIsNone(compute_badge_rect((0,1438,2560,1440),notify,rebar,88,44,dpi=120))

    def test_fullscreen_detection_excludes_desktop_and_taskbar(self):
        from taskbar_badge import should_hide_for_fullscreen
        mon=(0,0,2560,1440)
        self.assertFalse(should_hide_for_fullscreen((0,0,2560,1440),'Progman',mon,1))
        self.assertFalse(should_hide_for_fullscreen((0,0,2560,1440),'Shell_TrayWnd',mon,1))
        self.assertTrue(should_hide_for_fullscreen((0,0,2560,1440),'Chrome_WidgetWin_1',mon,1))
        self.assertTrue(should_hide_for_fullscreen((100,100,800,600),'SomeGame',mon,3))

    def test_badge_mount_failure_graceful_degradation_and_setting_persistence(self):
        from dashboard import Dashboard
        from taskbar_badge import TaskbarBadge
        b=TaskbarBadge(enabled=True)
        with patch.object(b,'_create_window',side_effect=OSError('mock create failed')):
            ok=b.start()
        self.assertFalse(ok)
        self.assertTrue(b.degraded)
        # Dashboard stays healthy if TaskbarBadge raises during startup, and setting persists
        with patch('dashboard.read_samples',return_value=[]), \
             patch('dashboard.TaskbarBadge.start',return_value=False), \
             patch('dashboard.QSystemTrayIcon.isSystemTrayAvailable',return_value=True):
            w=Dashboard(start_worker=False)
            self.addCleanup(lambda:(w.tray.hide(),w._cleanup_badge(),w.deleteLater()))
            self.assertTrue(w.tray.isVisible())
            self.assertTrue(w.badge_action.isChecked())
            w.badge_action.setChecked(False)
            APP.processEvents()
            self.assertEqual(str(w.settings.value('taskbar_badge')).lower(),'false')
            w.badge_action.setChecked(True)
            APP.processEvents()
            self.assertEqual(str(w.settings.value('taskbar_badge')).lower(),'true')

    def test_tray_and_visible_badge_are_mutually_exclusive(self):
        import taskbar_badge
        from dashboard import Dashboard

        geometry = {
            'tray_hwnd': 0,
            'tray_rect': (0, 1380, 2560, 1440),
            'notify_rect': (2200, 1380, 2560, 1440),
            'rebar_rect': (1143, 1380, 1308, 1440),
            'dpi': 120,
            'mon_rect': (0, 0, 2560, 1440),
            'fg_rect': (0, 0, 1000, 800),
            'fg_class': 'Notepad',
            'quns_state': 1,
        }
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp, \
             patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.QSettings', QSettings), \
             patch('dashboard.QSystemTrayIcon.isSystemTrayAvailable', return_value=True), \
             patch.object(taskbar_badge.TaskbarBadge, '_probe_taskbar_geometry', return_value=None) as probe:
            w = Dashboard(start_worker=False, settings_path=Path(tmp) / 'settings.ini')
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            self.assertTrue(w.tray.isVisible())
            self.assertFalse(w.badge.is_visible)

            probe.return_value = geometry
            set_window_pos = taskbar_badge._user32.SetWindowPos

            def show_after_hiding_tray(*args):
                self.assertFalse(w.tray.isVisible())
                return set_window_pos(*args)

            with patch.object(taskbar_badge._user32, 'SetWindowPos', side_effect=show_after_hiding_tray) as show:
                w.badge.sync()
                self.assertTrue(show.called)
            self.assertTrue(w.badge.is_visible)
            self.assertFalse(w.tray.isVisible())

            with patch.object(w.tray, 'showMessage') as message:
                w._show_low_battery_notice('电量低')
                message.assert_called_once()
                self.assertFalse(w.badge.is_visible)
                self.assertTrue(w.tray.isVisible())
                self.assertTrue(w.badge_action.isChecked())
                w._tray_notice_timer.stop()
                w._tray_notice_timer.timeout.emit()
            self.assertTrue(w.badge.is_visible)
            self.assertFalse(w.tray.isVisible())

            w.badge_action.setChecked(False)
            self.assertFalse(w.badge.is_visible)
            self.assertTrue(w.tray.isVisible())
            w.badge_action.setChecked(True)
            self.assertTrue(w.badge.is_visible)
            self.assertFalse(w.tray.isVisible())

            probe.return_value = dict(geometry, quns_state=3)
            w.badge.sync()
            self.assertFalse(w.badge.is_visible)
            self.assertTrue(w.tray.isVisible())

            probe.return_value = geometry
            with patch.object(taskbar_badge._user32, 'SetWindowPos', return_value=0):
                w.badge.sync()
            self.assertTrue(w.badge.degraded)
            self.assertFalse(w.badge.is_visible)
            self.assertTrue(w.tray.isVisible())

    def test_win32_layered_window_present_and_sync(self):
        from taskbar_badge import TaskbarBadge
        b=TaskbarBadge(enabled=True)
        self.addCleanup(b.destroy)
        self.assertTrue(b.start())
        mock_geo={
            'tray_hwnd': 0,
            'tray_rect': (0,1380,2560,1440),
            'notify_rect': (2200,1380,2560,1440),
            'rebar_rect': (1143,1380,1308,1440),
            'dpi': 120,
            'mon_rect': (0,0,2560,1440),
            'fg_rect': (0,0,1000,800),
            'fg_class': 'Notepad',
            'quns_state': 1,
        }
        with patch.object(b,'_probe_taskbar_geometry',return_value=mock_geo):
            b.update_state(48,stale=False,tooltip_text='48%')
            self.assertFalse(b.degraded)
            self.assertTrue(b._visible)
            self.assertIsNotNone(b._last_rect)
        b.destroy()
        self.assertIsNone(b._hwnd)


class IrisGreenhouseUiTests(unittest.TestCase):
    def test_topbar_navigation_window_size_and_badges(self):
        from PySide6.QtCore import Qt
        from dashboard import Dashboard
        with patch('dashboard.read_samples',return_value=[]):
            w=Dashboard(start_worker=False)
            self.addCleanup(lambda:(w.tray.hide(),w._cleanup_badge(),w.deleteLater()))
            self.assertEqual((w.width(),w.height()),(1080,700))
            self.assertEqual((w.minimumWidth(),w.minimumHeight()),(1080,700))
            self.assertEqual((w.maximumWidth(),w.maximumHeight()),(1080,700))
            self.assertFalse(bool(w.windowFlags() & Qt.WindowType.WindowMaximizeButtonHint))
            self.assertFalse(hasattr(w,'sidebar'))
            self.assertFalse(hasattr(w,'theme_box'))
            self.assertEqual(len(w.nav_buttons),3)
            self.assertEqual(w.topbar_inner.maximumWidth(),1240)
            self.assertEqual(w.pages.maximumWidth(),1240)
            self.assertEqual(w.statusbar_inner.maximumWidth(),1240)
            self.assertNotIn('373B:11D9',w.device_selector.currentText())
            for idx in (1,2,0):
                w.nav_buttons[idx].click()
                APP.processEvents()
                self.assertEqual(w.pages.currentIndex(),idx)
                self.assertTrue(w.nav_buttons[idx].property('active'))
            w.show()
            APP.processEvents()
            self.assertEqual(w.topbar_inner.x(),w.pages.x())
            self.assertEqual(w.pages.x(),w.statusbar_inner.x())
            self.assertEqual(w.topbar_inner.width(),w.pages.width())
            self.assertEqual(w.pages.width(),w.statusbar_inner.width())
            self.assertEqual(len(w.core_subcards),4)
            self.assertEqual(w.core_left_card.width(),340)
            self.assertGreaterEqual(w.core_right_card.width(),620)
            self.assertEqual(w.home_chart_note.text(),'持续记录中')
            # Low voltage (< 3722 mV, 10%) keeps top-right pill metric-only while slot pill marks low
            now=datetime.now().astimezone()
            ev=event();ev['voltage_mv']=3680;ev['percent']=10
            ev['last_success']=dict(at=now,percent=10,voltage_mv=3680)
            w.on_result(ev)
            self.assertNotIn('373B:11D9',w.device_selector.currentText())
            self.assertEqual(w.badge_est_type.text(),'● 电压估算')
            self.assertTrue(w.badge_low_extrap.isHidden())
            self.assertEqual(w.ring_widget.sub_text,'低段外推')
            self.assertEqual(w.slot_state_pill.text(),'低电')
            from build_info import VERSION_LABEL
            self.assertIn(VERSION_LABEL,w.status_right.text())
            self.assertIn('永久免费开源',w.status_right.text())

    def test_trend_chart_area_fill_and_isolated_points(self):
        from PySide6.QtCore import QPointF
        from dashboard import TrendChart
        from ui_theme import should_fill_chart_area
        wide_seg=[QPointF(50.0,60.0),QPointF(220.0,80.0)]
        narrow_seg=[QPointF(50.0,60.0),QPointF(56.0,64.0)]
        self.assertTrue(should_fill_chart_area([wide_seg],24))
        self.assertFalse(should_fill_chart_area([wide_seg],7*24))
        self.assertFalse(should_fill_chart_area([wide_seg],30*24))
        self.assertFalse(should_fill_chart_area([wide_seg],None))
        self.assertFalse(should_fill_chart_area([wide_seg]*13,24))
        self.assertFalse(should_fill_chart_area([narrow_seg],24))

        now=datetime.now().astimezone()
        # 30d data with isolated single point + multiple segments -> area fill disabled
        rows_30d=[
            dict(ts=now-timedelta(days=10),percent=80,mv=4167,display_percent=80,source='V0.2.1',recovered=False,query_mode='auto'),
            dict(ts=now-timedelta(days=5),percent=70,mv=4070,display_percent=70,source='V0.2.1',recovered=False,query_mode='auto'),
            dict(ts=now-timedelta(days=5)-timedelta(minutes=-5),percent=70,mv=4068,display_percent=70,source='V0.2.1',recovered=False,query_mode='auto'),
            dict(ts=now,percent=60,mv=3990,display_percent=60,source='V0.2.1',recovered=True,query_mode='auto'),
        ]
        chart=TrendChart()
        chart.resize(800,240)
        chart.set_data(rows_30d,'percent',show_firmware=True,auto_scale=False,period_hours=30*24)
        pm30=chart.grab()
        self.assertFalse(pm30.isNull())
        self.assertFalse(chart.last_area_filled)

        # 24h continuous wide segment -> area fill enabled
        rows_24h=[
            dict(ts=now-timedelta(hours=20)+timedelta(minutes=5*i),percent=60-(i%5),mv=3990-2*i,display_percent=60-(i%5),source='V0.2.1',recovered=False,query_mode='auto')
            for i in range(15)
        ]
        chart.set_data(rows_24h,'percent',show_firmware=True,auto_scale=True,period_hours=24)
        pm24=chart.grab()
        self.assertFalse(pm24.isNull())
        self.assertTrue(chart.last_area_filled)

    def test_y_axis_auto_scale_bounds_and_period_defaults(self):
        from dashboard import Dashboard
        from ui_theme import compute_y_axis_bounds, default_auto_scale_for_hours
        self.assertTrue(default_auto_scale_for_hours(1))
        self.assertTrue(default_auto_scale_for_hours(24))
        self.assertFalse(default_auto_scale_for_hours(7*24))
        self.assertFalse(default_auto_scale_for_hours(30*24))
        self.assertFalse(default_auto_scale_for_hours(None))

        low,high=compute_y_axis_bounds([48.0,52.0,56.0],'percent',auto_scale=True)
        self.assertGreater(low,35.0)
        self.assertLess(high,70.0)
        self.assertEqual((high-low)%4,0)
        self.assertEqual(compute_y_axis_bounds([48.0,56.0],'percent',auto_scale=False),(0.0,100.0))

        v_low,v_high=compute_y_axis_bounds([3.88,3.92],'mv',auto_scale=True)
        self.assertGreater(v_low,3.6)
        self.assertLess(v_high,4.2)

        with patch('dashboard.read_samples',return_value=[]):
            w=Dashboard(start_worker=False)
            self.addCleanup(lambda:(w.tray.hide(),w._cleanup_badge(),w.deleteLater()))
            # Home default is 24h -> auto_scale True
            self.assertTrue(w.home_auto_scale.isChecked())
            # History default is 30d -> auto_scale False
            self.assertFalse(w.history_auto_scale.isChecked())
            # Switching history to 24h enables auto_scale automatically
            w.history_period.setCurrentIndex(1)
            APP.processEvents()
            self.assertTrue(w.history_auto_scale.isChecked())
            # Switching history to 7d disables auto_scale automatically
            w.history_period.setCurrentIndex(2)
            APP.processEvents()
            self.assertFalse(w.history_auto_scale.isChecked())

    def test_toggle_switch_state_and_taskbar_badge_sync(self):
        from dashboard import Dashboard
        from ui_theme import ToggleSwitch
        sw=ToggleSwitch('测试开关')
        sw.resize(sw.sizeHint())
        self.assertFalse(sw.isChecked())
        pm_off=sw.grab()
        self.assertFalse(pm_off.isNull())
        sw.click()
        self.assertTrue(sw.isChecked())
        pm_on=sw.grab()
        self.assertFalse(pm_on.isNull())

        with patch('dashboard.read_samples',return_value=[]), patch('dashboard.TaskbarBadge.start',return_value=False):
            w=Dashboard(start_worker=False)
            self.addCleanup(lambda:(w.tray.hide(),w._cleanup_badge(),w.deleteLater()))
            w.taskbar_badge_switch.setChecked(False)
            APP.processEvents()
            self.assertFalse(w.badge_action.isChecked())
            self.assertEqual(str(w.settings.value('taskbar_badge')).lower(),'false')
            w.badge_action.setChecked(True)
            APP.processEvents()
            self.assertTrue(w.taskbar_badge_switch.isChecked())
            self.assertEqual(str(w.settings.value('taskbar_badge')).lower(),'true')

    def test_50000_rows_load_and_5000_points_render_performance(self):
        from dashboard import Dashboard
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root=Path(tmp)
            with patch.object(store,'APP_DIR',root), patch.object(store,'HISTORY_PATH',root/'v02.csv'), patch.object(store,'V01_HISTORY',root/'v01.csv'), patch.object(store,'SAMPLES_PATH',root/'battery_samples.v1.csv'):
                now=datetime.now().astimezone()
                base_ts=now-timedelta(days=180)
                with store.SAMPLES_PATH.open('w',encoding='utf-8-sig',newline='') as f:
                    writer=csv.writer(f);writer.writerow(store.HEADER)
                    rows_data=[]
                    for i in range(50000):
                        ts=(base_ts+timedelta(minutes=5*i)).isoformat(timespec='seconds')
                        pct=45+(i%20)
                        mv=3870+(i%120)
                        rows_data.append([1,f'q-{i}','',ts,ts,ts,'ATK F1 V2 Ultimate (8K)','dev-1','receiver_serial_hash',pct,1,1,mv,mv,'candidate_in_range','unknown',2,0,'auto',0,0,140.0,'unverified','0.6'])
                    writer.writerows(rows_data)
                t0=time.perf_counter()
                loaded=store.read_samples()
                load_ms=(time.perf_counter()-t0)*1000
                print(f'METRIC read_50000_rows_ms={load_ms:.2f}')
                self.assertEqual(len(loaded),50000)

                w=Dashboard(start_worker=False)
                self.addCleanup(lambda:(w.tray.hide(),w._cleanup_badge(),w.deleteLater()))
                w.resize(960,640)
                t1=time.perf_counter()
                w.history_chart.resize(880,240)
                w.history_chart.set_data(loaded[-5000:],'percent',show_firmware=True,auto_scale=True)
                pm=w.history_chart.grab()
                canvas_pm=w.centralWidget().grab()
                render_ms=(time.perf_counter()-t1)*1000
                print(f'METRIC render_5000_points_ms={render_ms:.2f}')
                self.assertFalse(pm.isNull())
                self.assertFalse(canvas_pm.isNull())
                self.assertLess(render_ms,1500.0)


class CleanRoomAndMultiDeviceV07Tests(unittest.TestCase):
    def test_repo_clean_of_mouse_tray_and_old_debug_env(self):
        root=Path(__file__).resolve().parents[1]
        self.assertFalse((root/'mouse_tray').exists())
        self.assertFalse((root/'upstream-README.md').exists())
        self.assertFalse((root/'upstream-pyproject.toml').exists())
        bad_hits=[]
        for p in root.rglob('*'):
            if not p.is_file():
                continue
            rel=p.relative_to(root).as_posix()
            if any(rel.startswith(prefix) for prefix in ('backup_', 'catalog_research/', '.venv/', '__pycache__/', 'analysis_reports/', '.test-temp/')):
                continue
            if p.suffix.lower() not in ('.py', '.txt', '.md', '.cmd', '.json', '.toml'):
                continue
            txt=p.read_text(encoding='utf-8', errors='ignore')
            # Allow test file itself only where asserting absence via string literals
            if rel == 'tests/test_reliability.py':
                continue
            if 'mouse_tray' in txt.lower() or 'mouse_tray_debug' in txt.lower():
                bad_hits.append(rel)
        self.assertEqual(bad_hits, [], f'Found forbidden legacy references in: {bad_hits}')

    def test_three_protocol_codecs_whitelist_and_unknown_charge(self):
        # 1) nordic52 with link_byte=1 must still keep charging_state='unknown'
        c52=Nordic52Codec()
        r52=c52.parse_response(packet(percent=80, voltage=4167, link=1))
        self.assertTrue(r52.present and r52.percent_valid)
        self.assertEqual(r52.percent,80)
        self.assertEqual(r52.voltage_mv,4167)
        self.assertEqual(r52.link_byte,1)
        self.assertIsNone(r52.charging)
        self.assertEqual(r52.charging_state,'unknown')

        # 2) nordic54 (BITMOUSE 0xFF05:0x0001 64B): dynamic checksum (0x7D wireless / 0x7C wired), no voltage on either link
        c54=Nordic54Codec()
        req_wl=c54.build_request(wired=False)
        self.assertEqual((len(req_wl), req_wl[0], req_wl[1], req_wl[2], req_wl[5], req_wl[6]), (64, 0x08, 0x7D, 0x72, 0x01, 0x07))
        req_wd=c54.build_request(wired=True)
        self.assertEqual((len(req_wd), req_wd[0], req_wd[1], req_wd[2], req_wd[5], req_wd[6]), (64, 0x08, 0x7C, 0x72, 0x00, 0x07))

        resp_wl=[0]*64
        resp_wl[0]=0x08;resp_wl[1]=0x72;resp_wl[2]=0x00;resp_wl[5]=0x07;resp_wl[6]=1;resp_wl[7]=77
        resp_wl[8]=0xAA;resp_wl[9]=0xBB  # buffer leftover must be ignored
        parsed_wl=c54.parse_response(resp_wl, wired=False)
        self.assertTrue(parsed_wl.present and parsed_wl.percent_valid)
        self.assertEqual(parsed_wl.percent,77)
        self.assertIsNone(parsed_wl.voltage_mv)
        self.assertIsNone(parsed_wl.voltage_raw)
        self.assertEqual(parsed_wl.voltage_validation,'not_supported_on_link')
        self.assertEqual(parsed_wl.charging_state,'unknown')

        resp_wd=[0]*64
        resp_wd[0]=0x08;resp_wd[1]=0x72;resp_wd[2]=0x00;resp_wd[5]=0x07;resp_wd[6]=1;resp_wd[7]=92
        resp_wd[8]=4250 & 0xFF;resp_wd[9]=(4250 >> 8) & 0xFF  # wired buffer leftover must ALSO be ignored
        parsed_wd=c54.parse_response(resp_wd, wired=True)
        self.assertEqual(parsed_wd.percent,92)
        self.assertIsNone(parsed_wd.voltage_mv)
        self.assertIsNone(parsed_wd.voltage_raw)
        self.assertEqual(parsed_wd.voltage_validation,'not_supported_on_link')
        self.assertIsNone(parsed_wd.charging)
        self.assertEqual(parsed_wd.charging_state,'unknown')

        resp_sleep=[0]*64
        resp_sleep[0]=0x08;resp_sleep[1]=0x72;resp_sleep[2]=0x01;resp_sleep[5]=0x07
        parsed_sleep=c54.parse_response(resp_sleep, wired=False)
        self.assertTrue(parsed_sleep.asleep)
        self.assertEqual(parsed_sleep.failure_reason,'device_asleep')

        # 3) nano_ff05 reserved codec must never build a 64B write request
        c_nano=NanoFf05Codec()
        self.assertEqual(c_nano.protocol_status,'pending_capture')
        self.assertIsNone(c_nano.build_request())
        self.assertEqual(c_nano.parse_response([0]*64).failure_reason,'protocol_pending_capture')

        # 4) Whitelist guard: unregistered 0xFF05 device must trigger 0 writes
        writes=[]
        class SpyDev:
            def open_path(self,p):writes.append(('open',p))
            def write(self,rep):writes.append(('write',rep));return len(rep)
            def read(self,l,timeout_ms=100):return []
            def close(self):pass
        unregistered_ff05=dict(vendor_id=0x9999, product_id=0x8888, interface_number=1,
                               usage_page=0xFF05, usage=0x0001, path=b'unknown-ff05', serial_number='S1')
        tmp=tempfile.TemporaryDirectory(dir=TEST_ROOT);self.addCleanup(tmp.cleanup)
        tq=TargetQuery(
            lambda:[unregistered_ff05],
            lambda:SpyDev(),
            lambda *a:nullcontext(),
            binding_store=BindingStore(Path(tmp.name)/'b.json'),
            legacy_history_probe=lambda:False,
        )
        res=tq('q-wl','auto',threading.Event())
        self.assertEqual(res['outcome'],'receiver_absent')
        self.assertEqual(writes,[])

        # 373B:1216 is now BITMOUSE (nordic54 64B), and must reject mismatched output_report_length != 64 with 0 writes
        nano_bad_len=dict(vendor_id=0x373B, product_id=0x1216, interface_number=1,
                          usage_page=0xFF05, usage=0x0001, output_report_length=17,
                          path=b'nano-ff05-bad', serial_number='N1')
        res_nano_bad=TargetQuery(
            lambda:[nano_bad_len],
            lambda:SpyDev(),
            lambda *a:nullcontext(),
            binding_store=BindingStore(Path(tmp.name)/'b.json'),
            legacy_history_probe=lambda:False,
        )('q-nano-bad','auto',threading.Event())
        self.assertEqual(res_nano_bad['outcome'],'interface_not_found')
        self.assertEqual(writes,[])

    def test_v04_equivalence_and_uncalibrated_degradation(self):
        from voltage_soc import (
            ATK_F1_V2_ULTIMATE_PROFILE, VoltageSocEstimator, estimate_series,
        )
        now=datetime.now().astimezone()
        replay_mvs=[(4340,0),(4255,0),(4167,0),(4099,0),(4160,0),(3981,0),(3877,0),(3981,0),(3995,1),(3690,0)]
        rows=[
            dict(ts=now+timedelta(minutes=5*i), percent=90-(i*5)%80, mv=mv, link_byte=lb, source='V0.7')
            for i,(mv,lb) in enumerate(replay_mvs)
        ]
        baseline_est=VoltageSocEstimator()
        baseline=[baseline_est.step(r['mv'], link_byte=r['link_byte']) for r in rows]
        enriched, _ = estimate_series(rows, lut_profile_id=ATK_F1_V2_ULTIMATE_PROFILE.profile_id)
        # Only the uncorroborated full readings change; voltage and gating stay identical.
        self.assertEqual([r['percent_est'] for r in enriched], [min(99, b.percent_est) for b in baseline])
        self.assertEqual([r['v_est_mv'] for r in enriched], [b.v_est_mv for b in baseline])
        self.assertEqual([r['sag_pending'] for r in enriched], [b.sag_pending for b in baseline])
        self.assertEqual([r['extrapolated_low'] for r in enriched], [b.extrapolated_low for b in baseline])

        # Uncalibrated model (lut_profile_id=None) skips LUT and uses firmware_reported
        uncal, uncal_est = estimate_series(rows, lut_profile_id=None)
        self.assertIsNone(uncal_est)
        self.assertTrue(all(r['percent_est'] is None for r in uncal))
        self.assertEqual([r['display_percent'] for r in uncal], [r['percent'] for r in rows])
        self.assertTrue(all(r['battery_source_mode']=='firmware_reported' for r in uncal))

    def test_v1_readonly_sha256_and_v2_multidevice_isolation(self):
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root=Path(tmp)
            v1_path=root/'battery_samples.v1.csv'
            v2_path=root/'battery_samples.v2.csv'
            now=datetime.now().astimezone()
            ts1=(now-timedelta(minutes=30)).isoformat(timespec='milliseconds')
            with v1_path.open('w',encoding='utf-8-sig',newline='') as f:
                w=csv.writer(f);w.writerow(store.HEADER)
                w.writerow([1,'v1-q1','',ts1,ts1,ts1,'ATK F1 V2 Ultimate (8K)','373b:11d9:f1serial00000001','receiver_serial_hash',65,1,1,4030,4030,'candidate_in_range','unknown',2,0,'auto',0,0,120.0,'unverified','0.2.1'])
            v1_sha_before=hashlib.sha256(v1_path.read_bytes()).hexdigest()

            with patch.object(store,'APP_DIR',root), \
                 patch.object(store,'HISTORY_PATH',root/'v02.csv'), \
                 patch.object(store,'V01_HISTORY',root/'v01.csv'), \
                 patch.object(store,'SAMPLES_PATH',v1_path), \
                 patch.object(store,'SAMPLES_V2_PATH',v2_path):
                self.assertTrue(store.has_legacy_f1_v1_history())
                e_f1=event('v2-q1')
                e_f1.update(device_uid='373b:11d9:f1serial00000001', device_id='373b:11d9:f1serial00000001',
                            vid_pid='373B:11D9', model_id='atk_f1_v2_ultimate', model_display_name='ATK F1 V2 Ultimate (8K)',
                            protocol_family='nordic52', link_mode='wireless_dongle', battery_source_mode='voltage_lut_1pct')
                e_m2=event('v2-q2')
                e_m2.update(percent=80, voltage_mv=4180, voltage_raw=4180,
                            device_uid='3554:f58a:secondmouse00002', device_id='3554:f58a:secondmouse00002',
                            vid_pid='3554:F58A', model_id='vxe_r1_pro_max', model_display_name='VXE R1 Pro Max',
                            protocol_family='nordic52', link_mode='wireless_dongle', battery_source_mode='firmware_reported')
                store.write_sample(e_f1)
                store.write_sample(e_m2)

                # v1 must stay byte-for-byte untouched
                self.assertEqual(hashlib.sha256(v1_path.read_bytes()).hexdigest(), v1_sha_before)
                # Filtered read for F1 with legacy enabled gets v1 + v2(F1) only
                f1_rows=store.read_samples(device_uid='373b:11d9:f1serial00000001', include_legacy_f1=True)
                self.assertEqual([r['query_id'] for r in f1_rows], ['v1-q1', 'v2-q1'])
                # Filtered read for Mouse 2 gets ONLY v2(M2), zero legacy or F1 contamination
                m2_rows=store.read_samples(device_uid='3554:f58a:secondmouse00002', include_legacy_f1=False)
                self.assertEqual([r['query_id'] for r in m2_rows], ['v2-q2'])

    def test_shared_pid_373b_11d9_binding_state_machine(self):
        reg=DeviceRegistry.load()
        rec=reg.get_receiver(0x373B, 0x11D9)
        self.assertIsNotNone(rec)
        self.assertTrue(rec.shared_pid_collision)

        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            bpath=Path(tmp)/'device_bindings.json'
            bstore=BindingStore(bpath)
            uid, basis = make_device_uid(0x373B, 0x11D9, 'SER-F1V2', b'path-1')

            # 1) Fresh env: no binding, no v1 history -> ambiguous_unbound, no recommendation, never writes binding
            r_fresh=resolve_binding(rec, uid, basis, reg, bstore, has_legacy_f1_v1_history=False)
            self.assertEqual(r_fresh.binding_state,'ambiguous_unbound')
            self.assertIsNone(r_fresh.bound_model)
            self.assertIsNone(r_fresh.recommended_model_id)
            self.assertFalse(bpath.exists())

            # 2) Upgrade env with v1 F1 history -> ambiguous_unbound + recommends atk_f1_v2_ultimate, still no auto-write
            r_upg=resolve_binding(rec, uid, basis, reg, bstore, has_legacy_f1_v1_history=True)
            self.assertEqual(r_upg.binding_state,'ambiguous_unbound')
            self.assertIsNone(r_upg.bound_model)
            self.assertEqual(r_upg.recommended_model_id,'atk_f1_v2_ultimate')
            self.assertFalse(bpath.exists())

            # 3) User confirms -> persists to device_bindings.json & next resolve becomes bound with F1 LUT
            bstore.set_binding(
                device_uid=uid, vid_pid='373B:11D9', selected_model_id='atk_f1_v2_ultimate',
                identity_basis=basis, include_legacy_v1_v01_v02=True,
            )
            r_bound=resolve_binding(rec, uid, basis, reg, bstore, has_legacy_f1_v1_history=True)
            self.assertEqual(r_bound.binding_state,'bound')
            self.assertIsNotNone(r_bound.bound_model)
            self.assertEqual(r_bound.bound_model.lut_profile_id,'atk_f1_v2_ultimate_cycle1_v1')

    def test_ui_collision_banner_confirm_and_badge_mount(self):
        from dashboard import Dashboard
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root=Path(tmp)
            bpath=root/'device_bindings.json'
            with patch('dashboard.read_samples',return_value=[]), \
                 patch('dashboard.BINDINGS_PATH', bpath), \
                 patch('dashboard.TaskbarBadge.start',return_value=True):
                w=Dashboard(start_worker=False)
                self.addCleanup(lambda:(w.tray.hide(),w._cleanup_badge(),w.deleteLater()))
                w.binding_store=BindingStore(bpath)
                now=datetime.now().astimezone()
                # Simulate ambiguous_unbound result on 373B:11D9 (4180 mV -> LUT would be 82%, firmware is 75%)
                ev=event('q-amb')
                ev.update(
                    percent=75, voltage_mv=4180, voltage_raw=4180,
                    device_uid='373b:11d9:amb123', device_id='373b:11d9:amb123',
                    vid_pid='373B:11D9', model_id=None, model_display_name='373B:11D9 (待确认型号)',
                    lut_profile_id=None, binding_state='ambiguous_unbound',
                    recommended_model_id='atk_f1_v2_ultimate',
                    candidate_models=[
                        dict(model_id='atk_f1_v2_ultimate', brand='ATK', display_name='ATK F1 V2 Ultimate (8K)', verification_tier='verified_hw', calibration_status='calibrated', lut_profile_id='atk_f1_v2_ultimate_cycle1_v1'),
                        dict(model_id='atk_a9_ultimate', brand='ATK', display_name='ATK A9 Ultimate', verification_tier='catalog_only', calibration_status='uncalibrated', lut_profile_id=None),
                    ],
                    last_success=dict(at=now, percent=75, voltage_mv=4180, link_byte=0, query_id='q-amb'),
                )
                w.on_result(ev)
                APP.processEvents()
                self.assertFalse(w.collision_banner.isHidden())
                self.assertEqual(w.main_pct.text(), '75%')  # Unbound -> firmware_reported, NOT 82%!
                self.assertEqual(w.collision_combo.currentData(), 'atk_f1_v2_ultimate')

                # User clicks confirm -> saves binding, hides banner, activates F1 LUT -> 82%
                w.confirm_ambiguous_model()
                APP.processEvents()
                self.assertTrue(w.collision_banner.isHidden())
                self.assertTrue(bpath.is_file())
                self.assertEqual(w.main_pct.text(), '82%')
                self.assertIsNotNone(w.badge)


class PackagedSmokeTests(unittest.TestCase):
    def run_smoke(self, root, screenshot, *, ini_path=None, launcher=None):
        env = {
            **os.environ,
            "QT_QPA_PLATFORM": "offscreen",
            "LOCALAPPDATA": str(root / "localappdata"),
            "ATK_BATTERY_DATA_DIR": str(root / "runtime"),
            "ATK_SMOKE_OUT": str(screenshot),
        }
        env.pop("ATK_SMOKE_INI", None)
        if ini_path is not None:
            env["ATK_SMOKE_INI"] = str(ini_path)
        return subprocess.run(
            [sys.executable, *(launcher or ("main.py",)), "--smoke"],
            cwd=Path(__file__).resolve().parents[1],
            env=env,
            timeout=30,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            creationflags=subprocess.CREATE_NO_WINDOW,
        )

    def test_smoke_runs_with_normal_instance_held_and_rejects_smoke_collision(self):
        from PySide6.QtGui import QImage
        from dashboard import SMOKE_MUTEX_NAME, singleton

        normal_lock = singleton()
        # None means a running instance already holds the normal mutex.
        if normal_lock is not None:
            kernel, handle = normal_lock
            self.addCleanup(kernel.CloseHandle, handle)
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root = Path(tmp)
            png = root / "smoke.png"
            result = self.run_smoke(root, png)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertFalse(QImage(str(png), "PNG").isNull())

            smoke_lock = singleton(SMOKE_MUTEX_NAME)
            self.assertIsNotNone(smoke_lock)
            smoke_kernel, smoke_handle = smoke_lock
            self.addCleanup(smoke_kernel.CloseHandle, smoke_handle)
            busy_png = root / "busy.png"
            result = self.run_smoke(root, busy_png)
            self.assertNotEqual(result.returncode, 0, result.stderr)
            self.assertFalse(busy_png.exists())

    def test_smoke_returns_failure_when_screenshot_cannot_be_saved(self):
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root = Path(tmp)
            png = root / "blocked.png"
            png.mkdir()
            result = self.run_smoke(root, png)
            self.assertNotEqual(result.returncode, 0, result.stderr)
            log = (root / "runtime" / "app.log").read_text(encoding="utf-8")
            self.assertIn("Could not save smoke screenshot", log)

    def test_smoke_uses_an_ini_with_or_without_an_explicit_path(self):
        probe = """
from pathlib import Path
from PySide6.QtCore import QSettings
import dashboard

class ProbeDashboard(dashboard.Dashboard):
    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        assert self.worker is None
        assert self.settings.format() == QSettings.Format.IniFormat
        self.settings.setValue("smoke_fixture", "isolated")
        self.settings.sync()
        Path(dashboard.APP_DIR / "ini-path.txt").write_text(self.settings.fileName(), encoding="utf-8")

dashboard.Dashboard = ProbeDashboard
raise SystemExit(dashboard.main())
"""
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            base = Path(tmp)
            for use_explicit_path in (True, False):
                with self.subTest(explicit=use_explicit_path):
                    root = base / str(use_explicit_path)
                    ini = root / "qt" / "smoke.ini" if use_explicit_path else None
                    result = self.run_smoke(root, root / "smoke.png", ini_path=ini, launcher=("-c", probe))
                    self.assertEqual(result.returncode, 0, result.stderr)
                    actual = Path((root / "runtime" / "ini-path.txt").read_text(encoding="utf-8"))
                    if ini is not None:
                        self.assertEqual(actual.resolve(), ini.resolve())
                        self.assertIn("smoke_fixture=isolated", ini.read_text(encoding="utf-8"))
                    else:
                        self.assertTrue(actual.is_absolute())
                        self.assertEqual(actual.suffix, ".ini")
                        self.assertFalse(actual.parent.exists())


class V08UiAndReleaseTests(unittest.TestCase):
    def test_cycle_metrics_and_sleep_gaps(self):
        from research import (
            compute_cycle_metrics, compute_sleep_gaps,
            format_cycle_elapsed, format_daily_drain, format_relative_age,
        )
        now = datetime.now().astimezone()
        rows = [
            dict(ts=now - timedelta(days=5), percent=25, mv=3740, source='V0.7', device_id='dev1'),
            dict(ts=now - timedelta(days=4, hours=23, minutes=5), percent=95, mv=4310, source='V0.7', device_id='dev1'),
            dict(ts=now - timedelta(days=4, hours=23), percent=100, mv=4340, source='V0.7', device_id='dev1'),
            dict(ts=now - timedelta(days=4), percent=90, mv=4230, source='V0.7', device_id='dev1'),
            # > 450s gap -> detected as sleep gap
            dict(ts=now - timedelta(days=2), percent=72, mv=4100, source='V0.7', device_id='dev1'),
            dict(ts=now, percent=60, mv=3990, source='V0.7', device_id='dev1'),
        ]
        m = compute_cycle_metrics(rows)
        self.assertIsNotNone(m)
        self.assertEqual(m.start_pct, 100)
        self.assertEqual(m.current_pct, 60)
        self.assertEqual(m.drop_pct, 40)
        self.assertGreaterEqual(len(m.sleep_gaps), 2)
        self.assertIsNotNone(m.avg_daily_drain)
        self.assertIn('天', format_cycle_elapsed(m.elapsed_seconds))
        self.assertIn('每日约', format_daily_drain(m.avg_daily_drain))
        self.assertEqual(format_daily_drain(None), '样本积累中')
        self.assertEqual(format_relative_age(now - timedelta(seconds=15), now=now), '刚刚')
        self.assertEqual(format_relative_age(now - timedelta(minutes=8), now=now), '8 分钟前')

        short_rows = [
            dict(ts=now - timedelta(minutes=20), percent=99, mv=4320, source='V0.7', device_id='dev1'),
            dict(ts=now, percent=99, mv=4318, source='V0.7', device_id='dev1'),
        ]
        m_short = compute_cycle_metrics(short_rows)
        self.assertIsNone(m_short.avg_daily_drain)
        self.assertEqual(len(compute_sleep_gaps(rows)), len(m.sleep_gaps) + 1)

    def test_offline_redacted_csv_and_zip_export(self):
        import zipfile
        from exporter import export_cycle_csv, export_redacted_diagnostic_zip, sanitize_text
        raw_secret = 'SN-998877-TOPSECRET'
        dirty = r'Path C:\Users\TestUser\AppData\Local\ATK\log.txt and \\?\hid#vid_373b&pid_11d9#8&abc and ' + raw_secret
        cleaned = sanitize_text(dirty, extra_secrets=[raw_secret])
        self.assertNotIn('TestUser', cleaned)
        self.assertNotIn(raw_secret, cleaned)
        self.assertNotIn('hid#vid_373b', cleaned)
        self.assertNotIn('C:\\', cleaned)

        now = datetime.now().astimezone()
        sample_rows = [
            dict(
                ts=now - timedelta(hours=2),
                timestamp_raw=r'C:\Users\TestUser\raw.csv',
                device_uid='373b:11d9:abcd1234',
                vid_pid='373B:11D9',
                model_id='atk_f1_v2_ultimate',
                protocol_family='nordic52',
                link_mode='wireless_dongle',
                battery_source_mode='voltage_lut_1pct',
                display_percent=84,
                percent=85,
                mv=4180,
                voltage_raw=4180,
                link_byte=0,
                query_mode='auto',
            )
        ]
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                export_cycle_csv(sample_rows, root / 'battery_samples.v1.csv')
            with self.assertRaises(ValueError):
                export_cycle_csv(sample_rows, root / 'battery_samples.v2.csv')

            csv_out = export_cycle_csv(sample_rows, root / 'cycle_redacted.csv')
            csv_body = csv_out.read_text(encoding='utf-8-sig')
            self.assertNotIn('TestUser', csv_body)
            self.assertIn('373B:11D9', csv_body)
            self.assertIn(',unknown,', csv_body)

            zip_out = export_redacted_diagnostic_zip(
                root / 'diag_redacted.zip',
                rows=sample_rows,
                device_info={
                    'device_uid': '373b:11d9:abcd1234',
                    'vid_pid': '373B:11D9',
                    'serial_number': raw_secret,
                    'device_path': r'\\?\hid#vid_373b&pid_11d9#8&1234',
                },
                extra_notes=dirty,
            )
            with zipfile.ZipFile(zip_out, 'r') as zf:
                names = set(zf.namelist())
                self.assertEqual(
                    names,
                    {
                        'manifest.json',
                        'device_profile_snapshot.json',
                        'hid_descriptors_sanitized.json',
                        'samples_redacted.csv',
                        'diagnostic_notes.txt',
                    },
                )
                for name in names:
                    txt = zf.read(name).decode('utf-8')
                    self.assertNotIn(raw_secret, txt)
                    self.assertNotIn('TestUser', txt)
                    self.assertNotIn('hid#vid_373b', txt)

    def test_v08_5_visual_states_custom_png_and_3_pages_smoke(self):
        from PySide6.QtGui import QImage
        from PySide6.QtWidgets import QLabel
        from build_info import APP_NAME, AUTHOR_HANDLE, AUTHOR_NAME, REPO_URL, VERSION_LABEL
        from dashboard import Dashboard
        now = datetime.now().astimezone()
        sample_rows = [
            dict(ts=now - timedelta(hours=6), percent=90, mv=4230, source='V0.7', device_id='dev1', recovered=False, query_mode='auto'),
            dict(ts=now - timedelta(hours=3), percent=85, mv=4185, source='V0.7', device_id='dev1', recovered=False, query_mode='auto'),
            dict(ts=now - timedelta(minutes=10), percent=85, mv=4180, source='V0.7', device_id='dev1', recovered=False, query_mode='auto'),
        ]
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            png_path = Path(tmp) / 'custom_mouse.png'
            img = QImage(64, 64, QImage.Format.Format_ARGB32)
            img.fill(0xFF7C64B8)
            self.assertTrue(img.save(str(png_path)))

            with patch('dashboard.read_samples', return_value=sample_rows), \
                 patch('dashboard.TaskbarBadge.start', return_value=False):
                w = Dashboard(start_worker=False)
                self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
                w.show()
                APP.processEvents()

                # State 1: Empty / initial disconnected wait
                pm_init = w.grab()
                self.assertFalse(pm_init.isNull())

                # State 2: Normal connected live voltage reading (84%) + clean footer summary
                ev_ok = event('q-ok')
                ev_ok.update(percent=85, voltage_mv=4180, link_mode='wireless_dongle', last_success=dict(at=now, percent=85, voltage_mv=4180, link_byte=0, query_id='q-ok'))
                w.on_result(ev_ok)
                self.assertEqual(w.badge_est_type.text(), '● 电压估算')
                self.assertEqual(w.slot_state_pill.text(), '实时')
                self.assertEqual(w.slot_link_val.text(), '2.4G 无线')
                self.assertNotIn('字段语义待验证', w.home_chart_note.text())
                self.assertNotIn('百分比平台期', w.home_chart_note.text())
                self.assertNotIn('字段语义待验证', w.history_desc.text())
                self.assertNotIn('百分比平台期', w.history_desc.text())
                self.assertIn('耗电', w.home_chart_note.text())
                self.assertIn('峰谷', w.history_desc.text())

                # State 3: Low battery (<=20%) — two consecutive frames confirm sag past V0.4 sag_gate, top-right stays metric-only
                ev_low = event('q-low-1')
                ev_low.update(percent=15, voltage_mv=3660, last_success=dict(at=now, percent=15, voltage_mv=3660, link_byte=0, query_id='q-low-1'))
                w.on_result(ev_low)
                ev_low2 = event('q-low-2')
                ev_low2.update(percent=15, voltage_mv=3660, last_success=dict(at=now, percent=15, voltage_mv=3660, link_byte=0, query_id='q-low-2'))
                w.on_result(ev_low2)
                self.assertEqual(w.badge_est_type.text(), '● 电压估算')
                self.assertEqual(w.slot_state_pill.text(), '低电')

                # State 4: Stale/sleeping disconnected snapshot prefixes "休眠前 "
                ev_sleep = event('q-sleep')
                ev_sleep.update(
                    connected=False, outcome='device_asleep', receiver_visibility='present',
                    last_success=dict(at=now - timedelta(minutes=25), percent=80, voltage_mv=4160, link_byte=0, query_id='q-ok'),
                )
                w.on_result(ev_sleep)
                self.assertEqual(w.slot_state_pill.text(), '休眠')
                self.assertTrue(w.home_chart_note.text().startswith('休眠前 '))

                # State 5: Firmware-only uncalibrated device (zero LUT hallucination)
                ev_fw = event('q-fw')
                ev_fw.update(
                    device_uid='373b:1199:fwonly', model_id='vxe_r1_pro_max', model_display_name='VXE R1 Pro Max',
                    brand='VXE', binding_state='bound', lut_profile_id=None, percent=70, voltage_mv=None,
                    last_success=dict(at=now, percent=70, voltage_mv=None, link_byte=0, query_id='q-fw'),
                )
                w.on_result(ev_fw)
                self.assertEqual(w.badge_est_type.text(), '● 固件原报')
                self.assertEqual(w.main_pct.text(), '70%')

                # Custom PNG import & reset + topbar taskbar pill sync
                w.ring_widget.set_custom_image(str(png_path))
                self.assertTrue(w.ring_widget.has_custom_image())
                w._on_custom_image_reset()
                self.assertFalse(w.ring_widget.has_custom_image())

                w.taskbar_pill.setChecked(False)
                APP.processEvents()
                self.assertFalse(w.taskbar_badge_switch.isChecked())
                self.assertFalse(w.badge_action.isChecked())

                # Verify segmented controls, legend updates, and all 3 pages render cleanly
                self.assertIn('— 电量变化', w.home_legend.text())
                self.assertIn('■ 休眠空窗', w.home_legend.text())
                self.assertFalse(hasattr(w, 'history_desc_help'))
                w.home_period_seg.set_current('cycle', emit_signal=True)
                w.home_mode_seg.set_current('mv', emit_signal=True)
                self.assertIn('— 电压变化', w.home_legend.text())
                for idx in (0, 1, 2):
                    w.select_page(idx)
                    APP.processEvents()
                    self.assertFalse(w.grab().isNull())
                self.assertEqual(w.windowTitle(), f'{APP_NAME} · {VERSION_LABEL}')
                title = next(label for label in w.findChildren(QLabel) if label.text() == '开源与声明')
                self.assertCountEqual(
                    [label.text() for label in title.parentWidget().findChildren(QLabel)],
                    [
                        '开源与声明',
                        '永久免费开源 · 谨防倒卖',
                        f'• {APP_NAME} {VERSION_LABEL} by {AUTHOR_NAME} ({AUTHOR_HANDLE})，以 GNU GPL-3.0-or-later 协议永久免费开源。\n'
                        f'• 项目主页：{REPO_URL} · 100% 本地离线运行，无联网与遥测。',
                        '充电状态保持 unknown。',
                    ],
                )

    def test_window_buttons_and_close_hides_to_tray_keeping_badge_alive(self):
        from PySide6.QtCore import Qt
        from dashboard import Dashboard
        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=True):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            flags = w.windowFlags()
            self.assertTrue(bool(flags & Qt.WindowType.WindowMinimizeButtonHint))
            self.assertTrue(bool(flags & Qt.WindowType.WindowCloseButtonHint))
            self.assertFalse(bool(flags & Qt.WindowType.WindowMaximizeButtonHint))
            self.assertIsNotNone(w.badge)
            w.show()
            APP.processEvents()
            self.assertTrue(w.isVisible())

            # Closing window hides to tray/background instead of quitting or destroying badge
            w.close()
            APP.processEvents()
            self.assertFalse(w.isVisible())
            self.assertFalse(w._closing)
            self.assertFalse(w.allow_quit)
            self.assertIsNotNone(w.badge)

    def test_adaptive_sleep_gap_thresholds_across_windows(self):
        from research import adaptive_sleep_gap_s, compute_sleep_gaps, chart_break
        self.assertEqual(adaptive_sleep_gap_s(1), 450)
        self.assertEqual(adaptive_sleep_gap_s(24), 2700)
        self.assertEqual(adaptive_sleep_gap_s(7 * 24), 10800)
        self.assertEqual(adaptive_sleep_gap_s('cycle'), 10800)
        self.assertEqual(adaptive_sleep_gap_s(30 * 24), 43200)
        self.assertEqual(adaptive_sleep_gap_s(None), 43200)

        now = datetime.now().astimezone()
        # 30-min, 2-hour, and 6-hour gaps
        r0 = dict(ts=now - timedelta(hours=10), percent=90, mv=4230, source='V0.7', device_id='dev1')
        r_30m = dict(ts=now - timedelta(hours=9, minutes=30), percent=89, mv=4220, source='V0.7', device_id='dev1')
        r_2h = dict(ts=now - timedelta(hours=7, minutes=30), percent=88, mv=4210, source='V0.7', device_id='dev1')
        r_6h = dict(ts=now - timedelta(hours=1, minutes=30), percent=86, mv=4190, source='V0.7', device_id='dev1')
        r_13h = dict(ts=now + timedelta(hours=11, minutes=30), percent=85, mv=4180, source='V0.7', device_id='dev1')
        series = [r0, r_30m, r_2h, r_6h, r_13h]

        # 24h (45m): 30m does NOT break; 2h, 6h, 13h break
        self.assertFalse(chart_break(r0, r_30m, gap_threshold_s=adaptive_sleep_gap_s(24)))
        self.assertEqual(len(compute_sleep_gaps(series, gap_threshold_s=adaptive_sleep_gap_s(24))), 3)

        # 7d / cycle (3h): 2h does NOT break; 6h, 13h break
        self.assertFalse(chart_break(r_30m, r_2h, gap_threshold_s=adaptive_sleep_gap_s(168)))
        self.assertEqual(len(compute_sleep_gaps(series, gap_threshold_s=adaptive_sleep_gap_s(168))), 2)

        # 30d (12h): 6h does NOT break (eliminates zebra stripes); only 13h breaks
        self.assertFalse(chart_break(r_2h, r_6h, gap_threshold_s=adaptive_sleep_gap_s(30 * 24)))
        self.assertEqual(len(compute_sleep_gaps(series, gap_threshold_s=adaptive_sleep_gap_s(30 * 24))), 1)

    def test_open_source_files_and_cleanliness(self):
        root = Path(__file__).resolve().parent.parent
        for rel in (
            'LICENSE',
            'README.md',
            '.gitignore',
            '.github/ISSUE_TEMPLATE/device_verification.yml',
            '.github/ISSUE_TEMPLATE/lut_calibration.yml',
        ):
            p = root / rel
            self.assertTrue(p.is_file(), f'Missing OSS file: {rel}')
            self.assertGreater(p.stat().st_size, 50)
        self.assertIn('GNU GENERAL PUBLIC LICENSE', (root / 'LICENSE').read_text(encoding='utf-8'))
        self.assertIn('永久免费开源', (root / 'README.md').read_text(encoding='utf-8'))
        self.assertIn('@liaman-li', (root / 'README.md').read_text(encoding='utf-8'))

        # Verify launcher cleanup & brand icon assets exist
        self.assertTrue((root / '启动 ATK-Pulse.cmd').is_file())
        self.assertFalse((root / '启动 ATK Battery V0.2.cmd').exists())
        self.assertFalse((root / 'v02_smoke.png').exists())
        self.assertFalse((root / 'v02_settings_smoke.png').exists())
        self.assertTrue((root / 'assets' / 'atk_pulse.ico').is_file())
        self.assertTrue((root / 'assets' / 'atk_pulse.png').is_file())

        # Verify zero mouse_tray / MOUSE_TRAY_DEBUG leakage & zero built-in mouse SVG silhouette
        for py in root.glob('*.py'):
            txt = py.read_text(encoding='utf-8')
            self.assertNotIn('mouse_tray', txt, f'Found mouse_tray in {py.name}')
            self.assertNotIn('MOUSE_TRAY_DEBUG', txt, f'Found MOUSE_TRAY_DEBUG in {py.name}')
        for fn in ('ui_theme.py', 'dashboard.py'):
            txt = (root / fn).read_text(encoding='utf-8')
            self.assertNotIn('QSvgRenderer', txt)
            self.assertNotIn('<svg', txt.lower())

    def test_v08_source_tags_brand_icon_author_and_frozen_autostart(self):
        from dashboard import Dashboard, load_app_icon
        icon = load_app_icon()
        self.assertFalse(icon.isNull())

        # Verify v2 source label reads 0.7.0 -> V0.7 and 0.8.0 -> V0.8 without rewriting v2 schema
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            root = Path(tmp)
            v2p = root / 'battery_samples.v2.csv'
            with patch.object(store, 'APP_DIR', root), \
                 patch.object(store, 'HISTORY_PATH', root / 'missing_v02.csv'), \
                 patch.object(store, 'V01_HISTORY', root / 'missing_v01.csv'), \
                 patch.object(store, 'SAMPLES_PATH', root / 'missing_v1.csv'), \
                 patch.object(store, 'SAMPLES_V2_PATH', v2p):
                ev_old = event('q-07')
                ev_old.update(vid_pid='373B:11D9', model_id='atk_f1_v2_ultimate', protocol_family='nordic52', link_mode='wireless_dongle', battery_source_mode='voltage_lut_1pct')
                with patch.object(store, 'APP_VERSION', '0.7.0'):
                    store.write_sample(ev_old)
                ev_new = event('q-08')
                ev_new.update(at=ev_old['at'] + timedelta(minutes=5), vid_pid='373B:11D9', model_id='atk_f1_v2_ultimate', protocol_family='nordic52', link_mode='wireless_dongle', battery_source_mode='voltage_lut_1pct')
                store.write_sample(ev_new)
                rows = store.read_samples()
                self.assertEqual([r['source'] for r in rows], ['V0.7', 'V0.8'])

        with patch('dashboard.read_samples', return_value=[]):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            self.assertIn('by @liaman-li', w.status_right.text())
            self.assertFalse(w.windowIcon().isNull())
            self.assertFalse(w.tray.icon().isNull())
            # Source mode vs frozen PyInstaller mode autostart command
            self.assertIn('main.py', Dashboard._autostart_command())
            with patch.object(sys, 'frozen', True, create=True), \
                 patch.object(sys, 'executable', r'C:\Apps\ATK-Pulse\ATK-Pulse.exe'):
                cmd = Dashboard._autostart_command()
                self.assertEqual(cmd, '"C:\\Apps\\ATK-Pulse\\ATK-Pulse.exe" --minimized')
                self.assertNotIn('main.py', cmd)

    def test_tray_hide_trims_backdrop_throttles_timer_and_defers_history(self):
        from dashboard import Dashboard, trim_process_working_set
        self.assertIsInstance(trim_process_working_set(), bool)
        with patch('dashboard.read_samples', return_value=[]):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            w.show()
            APP.processEvents()
            canvas = w.centralWidget()
            self.assertFalse(w._hidden_to_tray)
            self.assertEqual(w.tick.interval(), 1000)
            self.assertIsNotNone(canvas._cache_pm)

            # Hide to tray: clears cached backdrop pixmap, throttles tick to 5s, marks _hidden_to_tray
            w.hide()
            APP.processEvents()
            self.assertTrue(w._hidden_to_tray)
            self.assertIsNone(canvas._cache_pm)
            self.assertEqual(w.tick.interval(), 5000)

            # Live reading while hidden defers chart/table refresh_history
            now = datetime.now().astimezone()
            ev = event('q-bg')
            ev.update(last_success=dict(at=now, percent=80, voltage_mv=4160, link_byte=0, query_id='q-bg'))
            with patch.object(w, 'refresh_history') as mock_ref:
                w.on_result(ev)
                mock_ref.assert_not_called()
            self.assertTrue(w._history_dirty)

            # Restoring window flushes deferred history & restores 1s timer
            with patch.object(w, 'refresh_history') as mock_ref:
                w.show()
                APP.processEvents()
                mock_ref.assert_called_once()
            self.assertFalse(w._hidden_to_tray)
            self.assertFalse(w._history_dirty)
            self.assertEqual(w.tick.interval(), 1000)


class V081EcosystemTests(unittest.TestCase):
    def test_x1_ultimate_community_verification_is_scoped_to_reported_wireless_pair(self):
        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            bstore = BindingStore(Path(tmp) / 'bindings.json')
            cases = (
                (0x101B, 46, 'compx_cid_2_46', 'ATK X1 Ultimate', 'verified_community'),
                (0x101B, 43, 'compx_cid_2_43', 'ATK X1 Ultra', 'catalog_only'),
                (0x1278, 46, 'compx_cid_2_46', 'ATK X1 Ultimate', 'catalog_only'),
                (0x103D, None, 'compx_wired_373b_103d', 'ATK X1 Ultimate', 'catalog_only'),
            )
            for pid, mid, model_id, display_name, verification_tier in cases:
                with self.subTest(pid=f'{pid:04X}', mid=mid):
                    dev = Mock()
                    dev.write.side_effect = len
                    battery_reply = packet(percent=75, voltage=4000)
                    if mid is None:
                        dev.read.side_effect = [[], battery_reply]
                    else:
                        identity_reply = [8, 0x10, 0, 0, 0, 2, 2, mid, *([0] * 9)]
                        identity_reply[-1] = (0x55 - sum(identity_reply)) % 256
                        dev.read.side_effect = [[], battery_reply, identity_reply]
                    devices = [collection(product_id=pid, output_report_length=17)]
                    query = TargetQuery(
                        lambda: devices, lambda: dev, lambda *args: nullcontext(),
                        binding_store=bstore, legacy_history_probe=lambda: False,
                    )
                    reading = query('q-x1-ultimate', 'auto', threading.Event())
                    self.assertEqual(reading['outcome'], 'success')
                    self.assertEqual(reading['cid_mid'], None if mid is None else f'2,{mid}')
                    self.assertEqual(reading['model_id'], model_id)
                    self.assertEqual(reading['model_display_name'], display_name)
                    self.assertEqual(reading['verification_tier'], verification_tier)
                    self.assertEqual(reading['calibration_status'], 'uncalibrated')
                    self.assertEqual(reading['battery_source_mode'], 'firmware_reported')
                    self.assertEqual(reading['charging_state'], 'unknown')
                    self.assertIsNone(reading['lut_profile_id'])
                    self.assertEqual(reading['percent'], 75)
                    self.assertEqual(reading['voltage_mv'], 4000)
                    expected_commands = [0x04] if mid is None else [0x04, 0x10]
                    self.assertEqual([call.args[0][1] for call in dev.write.call_args_list], expected_commands)

    def test_v081_hid_caps_length_guard_10c9_and_12af_cross_protocol(self):
        reg = DeviceRegistry.load()
        compx_cnt = sum(1 for r in reg.receiver_list() if r.protocol_family == 'nordic52')
        bitmouse_cnt = sum(1 for r in reg.receiver_list() if r.protocol_family == 'nordic54')
        self.assertGreaterEqual(compx_cnt, 194)
        self.assertEqual(bitmouse_cnt, 96)
        self.assertGreaterEqual(len(reg.compx_cid_mid_catalog), 160)
        for z_mid in ('atk_z1_pro', 'atk_z1_pro_max', 'atk_z1_ultra', 'atk_z1_ultimate_2', 'atk_z1_ultimate_2_plus'):
            m = reg.get_model(z_mid)
            self.assertIsNotNone(m)
            self.assertIsNone(m.lut_profile_id)
        for bad_vp in ((0x373B, 0x1262), (0x373B, 0x1203), (0x3554, 0xFA09), (0x3554, 0xF400), (0x373B, 0x2151)):
            self.assertTrue(reg.is_excluded(*bad_vp))
            self.assertEqual(reg.get_receivers(*bad_vp), [])

        tmp = tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        bstore = BindingStore(Path(tmp.name) / 'b.json')

        # 1) 373B:10C9 exposes two 0xFF02:0x0002 interfaces (19B report 0x13 vs 17B report 0x08);
        #    caps_probe must skip 19B and query ONLY the 17B path.
        opened_paths = []
        class Dev10C9:
            def open_path(self, p): opened_paths.append(p)
            def write(self, rep): return len(rep)
            def read(self, l, timeout_ms=100): return packet(percent=65, voltage=4010)
            def close(self): pass

        devs_10c9 = [
            dict(vendor_id=0x373B, product_id=0x10C9, interface_number=1, usage_page=0xFF02, usage=0x0002,
                 path=r'\\?\hid#vid_373b&pid_10c9&mi_01#19b', serial_number='S10C9'),
            dict(vendor_id=0x373B, product_id=0x10C9, interface_number=1, usage_page=0xFF02, usage=0x0002,
                 path=r'\\?\hid#vid_373b&pid_10c9&mi_01#17b', serial_number='S10C9'),
        ]
        caps_10c9 = lambda p: (19, 19) if '19b' in str(p) else (17, 17)
        tx1 = HidTransport(enumerate_fn=lambda: devs_10c9, device_factory=lambda: Dev10C9(), caps_probe=caps_10c9)
        res1 = TargetQuery(transport=tx1, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)('q-10c9', 'auto', threading.Event())
        self.assertTrue(res1['connected'])
        self.assertEqual(res1['percent'], 65)
        self.assertTrue(all('17b' in str(p) for p in opened_paths))

        # 2) Real Windows HID path with unknown (None, None) output length must be rejected (0 writes)
        writes_unk = []
        class SpyDev:
            def open_path(self, p): writes_unk.append(('open', p))
            def write(self, rep): writes_unk.append(('write', rep)); return len(rep)
            def read(self, l, timeout_ms=100): return []
            def close(self): pass
        devs_unk = [dict(vendor_id=0x373B, product_id=0x1278, interface_number=1, usage_page=0xFF02, usage=0x0002,
                         path=r'\\?\hid#vid_373b&pid_1278&mi_01#unk', serial_number='SUNK')]
        tx_unk = HidTransport(enumerate_fn=lambda: devs_unk, device_factory=lambda: SpyDev(), caps_probe=lambda p: (None, None))
        res_unk = TargetQuery(transport=tx_unk, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)('q-unk', 'auto', threading.Event())
        self.assertEqual(res_unk['outcome'], 'interface_not_found')
        self.assertEqual(writes_unk, [])

        # 3) 373B:12AF cross-protocol disambiguation:
        #    - 0xFF02:0x0002 + 17B -> nordic52 wired (ATK Y9 Ultimate +)
        #    - 0xFF05:0x0001 + 64B -> nordic54 wireless (BITMOUSE dongle)
        devs_12af_compx = [dict(vendor_id=0x373B, product_id=0x12AF, interface_number=1, usage_page=0xFF02, usage=0x0002,
                                path=r'\\?\hid#vid_373b&pid_12af#compx', serial_number='S12AFC')]
        tx_12af_c = HidTransport(enumerate_fn=lambda: devs_12af_compx, device_factory=lambda: Dev10C9(), caps_probe=lambda p: (17, 17))
        res_12af_c = TargetQuery(transport=tx_12af_c, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)('q-12af-c', 'auto', threading.Event())
        self.assertTrue(res_12af_c['connected'])
        self.assertEqual(res_12af_c['protocol_family'], 'nordic52')
        self.assertEqual(res_12af_c['link_mode'], 'wired_usb')

        class DevBitmouse:
            def open_path(self, p): pass
            def write(self, rep): return len(rep)
            def read(self, l, timeout_ms=100):
                r = [0] * 64
                r[0] = 0x08; r[1] = 0x72; r[2] = 0x00; r[5] = 0x07; r[6] = 1; r[7] = 88
                return r
            def close(self): pass
        devs_12af_bit = [dict(vendor_id=0x373B, product_id=0x12AF, interface_number=1, usage_page=0xFF05, usage=0x0001,
                              path=r'\\?\hid#vid_373b&pid_12af#bit', serial_number='S12AFB')]
        tx_12af_b = HidTransport(enumerate_fn=lambda: devs_12af_bit, device_factory=lambda: DevBitmouse(), caps_probe=lambda p: (64, 64))
        res_12af_b = TargetQuery(transport=tx_12af_b, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)('q-12af-b', 'auto', threading.Event())
        self.assertTrue(res_12af_b['connected'])
        self.assertEqual(res_12af_b['protocol_family'], 'nordic54')
        self.assertEqual(res_12af_b['percent'], 88)
        self.assertIsNone(res_12af_b['voltage_mv'])

    def test_v081_compx_cid_mid_z1_f1_cache_and_sleep_fallback(self):
        def cid_mid_pkt(cid, mid):
            p = [8, 0x10, 0, 0, 0, 2, cid, mid, 0, 0, 0, 0, 0, 0, 0, 0, 0]
            p[-1] = (0x55 - sum(p)) % 256
            return p

        tmp = tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        bstore = BindingStore(Path(tmp.name) / 'b.json')

        # 1) Generic 373B:1278 answering 0x10 -> (1, 19) = ATK Z1 Ultimate 2.0 (uncalibrated firmware_reported) + session cache
        writes_z1 = []
        class Z1DongleDev:
            last_cmd = None
            def open_path(self, p): pass
            def write(self, rep):
                self.last_cmd = rep[1]
                writes_z1.append(rep[1])
                return len(rep)
            def read(self, l, timeout_ms=100):
                if self.last_cmd == 0x10:
                    return cid_mid_pkt(1, 19)
                return packet(percent=75, voltage=4180)
            def close(self): pass

        dev_1278 = [dict(vendor_id=0x373B, product_id=0x1278, interface_number=1, usage_page=0xFF02, usage=0x0002,
                         output_report_length=17, path=b'fake-1278-z1', serial_number='SZ1U')]
        tq_z1 = TargetQuery(lambda: dev_1278, lambda: Z1DongleDev(), lambda *a: nullcontext(),
                            binding_store=bstore, legacy_history_probe=lambda: False)
        r1 = tq_z1('q-z1-1', 'auto', threading.Event())
        r2 = tq_z1('q-z1-2', 'auto', threading.Event())
        self.assertTrue(r1['connected'] and r2['connected'])
        self.assertEqual(r1['model_display_name'], 'ATK Z1 Ultimate 2.0')
        self.assertEqual(r1['cid_mid'], '1,19')
        self.assertIsNone(r1['lut_profile_id'])
        self.assertEqual(r1['calibration_status'], 'uncalibrated')
        self.assertEqual(r1['battery_source_mode'], 'firmware_reported')
        self.assertEqual(writes_z1.count(0x10), 1)  # cached on 2nd poll

        # 2) Generic 373B:1278 answering 0x10 -> (1, 8) = ATK F1 V2 Ultimate (calibrated LUT active)
        class F1DongleDev(Z1DongleDev):
            def read(self, l, timeout_ms=100):
                if self.last_cmd == 0x10:
                    return cid_mid_pkt(1, 8)
                return packet(percent=80, voltage=4180)
        dev_f1_1278 = [dict(vendor_id=0x373B, product_id=0x1278, interface_number=1, usage_page=0xFF02, usage=0x0002,
                            output_report_length=17, path=b'fake-1278-f1', serial_number='SF1V2')]
        r_f1 = TargetQuery(lambda: dev_f1_1278, lambda: F1DongleDev(), lambda *a: nullcontext(),
                           binding_store=bstore, legacy_history_probe=lambda: False)('q-f1-1278', 'auto', threading.Event())
        self.assertEqual(r_f1['model_id'], 'atk_f1_v2_ultimate')
        self.assertEqual(r_f1['lut_profile_id'], 'atk_f1_v2_ultimate_cycle1_v1')
        self.assertEqual(r_f1['battery_source_mode'], 'voltage_lut_1pct')

        # 3) Wired 373B:11E4 -> F1 V2 Ultimate (LUT) vs wired 373B:1201 -> Z1 Ultimate 2.0 (no LUT)
        class WiredBatDev:
            def open_path(self, p): pass
            def write(self, rep): return len(rep)
            def read(self, l, timeout_ms=100): return packet(percent=70, voltage=4105)
            def close(self): pass
        r_f1_w = TargetQuery(
            lambda: [dict(vendor_id=0x373B, product_id=0x11E4, interface_number=1, usage_page=0xFF02, usage=0x0002,
                          output_report_length=17, path=b'w-11e4', serial_number='WF1')],
            lambda: WiredBatDev(), lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False,
        )('q-w-f1', 'auto', threading.Event())
        self.assertEqual(r_f1_w['model_id'], 'atk_f1_v2_ultimate')
        self.assertEqual(r_f1_w['lut_profile_id'], 'atk_f1_v2_ultimate_cycle1_v1')

        r_z1_w = TargetQuery(
            lambda: [dict(vendor_id=0x373B, product_id=0x1201, interface_number=1, usage_page=0xFF02, usage=0x0002,
                          output_report_length=17, path=b'w-1201', serial_number='WZ1')],
            lambda: WiredBatDev(), lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False,
        )('q-w-z1', 'auto', threading.Event())
        self.assertEqual(r_z1_w['model_id'], 'atk_z1_ultimate_2')
        self.assertIsNone(r_z1_w['lut_profile_id'])

        # 4) If 0x10 returns no reply (mouse asleep right after 0x04), 0x04 battery reading STILL succeeds!
        class Timeout10Dev:
            last_cmd = None
            def open_path(self, p): pass
            def write(self, rep): self.last_cmd = rep[1]; return len(rep)
            def read(self, l, timeout_ms=100):
                if self.last_cmd == 0x10:
                    return []
                return packet(percent=60, voltage=3990)
            def close(self): pass
        tx_tmo = HidTransport(enumerate_fn=lambda: dev_1278, device_factory=lambda: Timeout10Dev(),
                              read_timeout_ms=100, slice_timeout_ms=40, write_delay_s=0.01)
        r_tmo = TargetQuery(transport=tx_tmo, guard=lambda *a: nullcontext(), binding_store=bstore,
                            legacy_history_probe=lambda: False)('q-tmo10', 'auto', threading.Event())
        self.assertTrue(r_tmo['connected'])
        self.assertEqual(r_tmo['percent'], 60)
        self.assertIsNone(r_tmo['cid_mid'])
        self.assertIsNone(r_tmo['lut_profile_id'])

    def test_v081_nordic54_bitmouse_checksum_and_no_voltage(self):
        c54 = Nordic54Codec()
        req_wl = c54.build_request(wired=False)
        req_wd = c54.build_request(wired=True)
        self.assertEqual(req_wl[1], sum(req_wl[2:]) & 0xFF)
        self.assertEqual(req_wl[1], 0x7D)
        self.assertEqual(req_wd[1], sum(req_wd[2:]) & 0xFF)
        self.assertEqual(req_wd[1], 0x7C)

        # Declared payload length 0 must be rejected
        bad_len = [0] * 64
        bad_len[0] = 0x08; bad_len[1] = 0x72; bad_len[2] = 0x00; bad_len[5] = 0x07; bad_len[6] = 0; bad_len[7] = 50
        self.assertEqual(c54.parse_response(bad_len, wired=True).failure_reason, 'invalid_length')

        # Error status 0xFF maps to asleep
        err_rep = [0] * 64
        err_rep[0] = 0x08; err_rep[1] = 0x72; err_rep[2] = 0xFF; err_rep[5] = 0x07
        self.assertTrue(c54.parse_response(err_rep, wired=False).asleep)

        # Even with 4250 mV-like bytes in 8..9 on wired link, voltage_mv MUST remain None
        ok_wd = [0] * 64
        ok_wd[0] = 0x08; ok_wd[1] = 0x72; ok_wd[2] = 0x00; ok_wd[5] = 0x07; ok_wd[6] = 1; ok_wd[7] = 85
        ok_wd[8] = 0x9A; ok_wd[9] = 0x10
        parsed = c54.parse_response(ok_wd, wired=True)
        self.assertTrue(parsed.present and parsed.percent_valid)
        self.assertEqual(parsed.percent, 85)
        self.assertIsNone(parsed.voltage_mv)
        self.assertIsNone(parsed.voltage_raw)

    def test_v081_unmatched_ui_no_f1_hardcode_and_diag_hid_redaction(self):
        import zipfile
        from dashboard import Dashboard
        from exporter import collect_sanitized_ecosystem_hid_descriptors, export_redacted_diagnostic_zip

        # 1) UI unmatched & unregistered ecosystem device shows no F1 V2 / 11D9 hardcoding
        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=False):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            self.assertNotIn('F1 V2', w.card_model_label.text())
            self.assertNotIn('11D9', w.profile_device_label.text())

            now = datetime.now().astimezone()
            ev_unreg = dict(
                query_id='q-unreg', mode='auto', manual=False, connected=False,
                outcome='receiver_absent', receiver=False, receiver_visibility='absent',
                at=now, started_at=now, completed_at=now, elapsed_ms=1.0,
                vid_pid=None, model_id=None, model_display_name='未检测到已适配设备',
                brand='ATK-Pulse', lut_profile_id=None, binding_state='unknown',
                unregistered_ecosystem_vid_pids=['373B:108C'], last_success=None,
            )
            w.on_result(ev_unreg)
            APP.processEvents()
            self.assertNotIn('F1 V2', w.card_model_label.text())
            self.assertIn('373B:108C', w.card_model_label.text())
            self.assertIn('373B:108C', w.profile_device_label.text())
            self.assertEqual(w.slot_state_pill.text(), '未适配')
            self.assertNotIn('F1 V2', w.tray.toolTip())
            self.assertNotIn('F1 V2', w.badge.tooltip_text)

            ev_empty = dict(ev_unreg, unregistered_ecosystem_vid_pids=[])
            w.on_result(ev_empty)
            APP.processEvents()
            self.assertEqual(w.card_model_label.text(), '未检测到已适配设备')
            self.assertEqual(w.slot_state_pill.text(), '未连接')

        # 2) Read-only sanitized HID enumeration filters non-ecosystem VIDs and strips raw path/serial
        raw_devs = [
            dict(vendor_id=0x046D, product_id=0xC548, interface_number=0, usage_page=0xFF00, usage=0x0001,
                 product_string='Logi Bolt', manufacturer_string='Logitech', serial_number='LOGI-1',
                 path=br'\\?\hid#vid_046d&pid_c548#secret'),
            dict(vendor_id=0x373B, product_id=0x108C, interface_number=1, usage_page=0xFFB3, usage=0x0001,
                 product_string='ATK 8k Dongle Nearlink Version', manufacturer_string='ATK', serial_number='ATK-SECRET-SN',
                 path=br'\\?\hid#vid_373b&pid_108c&mi_01#user_secret_path'),
        ]
        sanitized = collect_sanitized_ecosystem_hid_descriptors(
            enumerate_fn=lambda: raw_devs,
            caps_probe=lambda p: (64, 64),
        )
        self.assertEqual(len(sanitized), 1)
        item = sanitized[0]
        self.assertEqual(item['vid_pid'], '373B:108C')
        self.assertEqual(item['usage_page'], '0xFFB3')
        self.assertEqual(item['output_report_length'], 64)
        self.assertIsNone(item['feature_report_length'])
        self.assertTrue(item['has_serial'])
        self.assertTrue(bool(item['path_hash']))
        self.assertNotIn('ATK-SECRET-SN', json.dumps(item))
        self.assertNotIn('user_secret_path', json.dumps(item))

        with tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            zip_path = export_redacted_diagnostic_zip(
                Path(tmp) / 'diag_unmatched.zip',
                rows=[],
                device_info={'vid_pid': None, 'model_id': None, 'outcome': 'receiver_absent'},
                hid_descriptors=raw_devs,
            )
            with zipfile.ZipFile(zip_path, 'r') as zf:
                hid_txt = zf.read('hid_descriptors_sanitized.json').decode('utf-8')
                snap_txt = zf.read('device_profile_snapshot.json').decode('utf-8')
                self.assertIn('373B:108C', hid_txt)
                self.assertNotIn('046D', hid_txt)
                self.assertNotIn('ATK-SECRET-SN', hid_txt)
                self.assertNotIn('user_secret_path', hid_txt)
                self.assertNotIn('373B:11D9', snap_txt)
                self.assertNotIn('atk_f1_v2_ultimate', snap_txt)

    def test_diagnostic_zip_preserves_feature_report_lengths(self):
        import zipfile
        from exporter import collect_sanitized_ecosystem_hid_descriptors, export_redacted_diagnostic_zip

        username = 'FeatureTestUser'
        hostname = 'FeatureTestPC'
        serial = 'FEATURE-PRIVATE-SERIAL'
        private_path = r'D:\FeaturePrivate\trace.csv'
        first_path = br'\\?\hid#vid_373b&pid_11d9#private_collection'
        zero_path = b'fake-zero-feature'
        raw = [
            collection(first_path, interface_number=1, serial_number=serial,
                       product_string=f'ATK {username} {hostname}', manufacturer_string=private_path),
            collection(zero_path, interface_number=2, output_report_length=0),
            collection(b'fake-known-io', interface_number=3,
                       output_report_length=17, input_report_length=17),
        ]
        with patch.dict(os.environ, {'USERNAME': username, 'COMPUTERNAME': hostname}), \
             patch('protocols.hid_transport.query_hid_report_lengths',
                   side_effect=[(0, 65, 9), (0, 65, 0)]) as caps_probe, \
             tempfile.TemporaryDirectory(dir=TEST_ROOT) as tmp:
            descriptors = collect_sanitized_ecosystem_hid_descriptors(enumerate_fn=lambda: raw)
            self.assertEqual([call.args for call in caps_probe.call_args_list], [(first_path,), (zero_path,)])
            target = export_redacted_diagnostic_zip(
                Path(tmp) / 'diagnostic.zip',
                hid_descriptors=descriptors,
                device_info={'serial_number': serial},
                extra_notes=f'{username} {hostname} {private_path} {serial}',
            )
            with zipfile.ZipFile(target) as zf:
                exported = json.loads(zf.read('hid_descriptors_sanitized.json'))
                self.assertEqual(exported, descriptors)
                self.assertEqual(json.loads(zf.read('manifest.json'))['hid_descriptor_count'], 3)
                self.assertEqual([item['feature_report_length'] for item in exported], [9, 0, None])
                self.assertEqual([item['input_report_length'] for item in exported], [65, 65, 17])
                self.assertEqual([item['output_report_length'] for item in exported], [0, 0, 17])
                self.assertEqual(exported[0]['vid_pid'], '373B:11D9')
                self.assertEqual(exported[0]['usage_page'], '0xFF02')
                self.assertTrue(exported[0]['has_serial'])
                self.assertTrue(exported[0]['path_hash'])
                for name in zf.namelist():
                    contents = zf.read(name).decode('utf-8')
                    for secret in (username, hostname, 'FeaturePrivate', serial, 'private_collection'):
                        with self.subTest(member=name, secret=secret):
                            self.assertNotIn(secret, contents)

    def test_v081_device_change_trailing_coalesce_and_bounded_replug_retry(self):
        from dashboard import Dashboard

        class FakeWorker:
            def __init__(self):
                self.resumes = 0

            def resume(self):
                self.resumes += 1

        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=False):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            w.worker = FakeWorker()

            # Leading-edge device removal resumes immediately and arms bounded retries
            self.assertTrue(w.handle_native_event(0x0219, 0x8004, now=100.0))
            self.assertEqual(w.worker.resumes, 1)
            self.assertEqual(w._replug_retries_remaining, len(w.REPLUG_RETRY_DELAYS_MS))

            # Quick replug + devnodes burst inside 4s window must schedule trailing refresh
            self.assertFalse(w.handle_native_event(0x0219, 0x8000, now=101.5))
            self.assertTrue(w._device_change_trailing_timer.isActive())
            self.assertFalse(w.handle_native_event(0x0219, 7, now=102.0))
            self.assertTrue(w._device_change_trailing_timer.isActive())

            # Trailing timer fires one coalesced resume
            w._device_change_trailing_timer.stop()
            w._on_device_change_trailing_timeout(now=103.2)
            self.assertEqual(w.worker.resumes, 2)
            self.assertEqual(w._replug_retries_remaining, len(w.REPLUG_RETRY_DELAYS_MS))

            now = datetime.now().astimezone()
            absent_ev = dict(
                query_id='q-absent', mode='auto', manual=False, connected=False,
                outcome='receiver_absent', receiver=False, receiver_visibility='absent',
                at=now, started_at=now, completed_at=now, elapsed_ms=5.0,
                vid_pid=None, model_id=None, lut_profile_id=None, binding_state='unknown',
                last_success=None,
            )

            # Bounded follow-up checks on early receiver_absent: max len(REPLUG_RETRY_DELAYS_MS) == 2
            w.on_result(dict(absent_ev, query_id='q-abs-1'))
            self.assertTrue(w._replug_retry_timer.isActive())
            self.assertEqual(w._replug_retries_remaining, 1)
            w._replug_retry_timer.stop()
            w._on_replug_retry_timeout()
            self.assertEqual(w.worker.resumes, 3)

            w.on_result(dict(absent_ev, query_id='q-abs-2'))
            self.assertTrue(w._replug_retry_timer.isActive())
            self.assertEqual(w._replug_retries_remaining, 0)
            w._replug_retry_timer.stop()
            w._on_replug_retry_timeout()
            self.assertEqual(w.worker.resumes, 4)

            # Third receiver_absent must NOT re-arm (no infinite loop)
            w.on_result(dict(absent_ev, query_id='q-abs-3'))
            self.assertFalse(w._replug_retry_timer.isActive())
            self.assertEqual(w._replug_retries_remaining, 0)

            # Replug outside window re-arms; stale 'cancelled' result must not clear retries; connect clears them
            self.assertTrue(w.handle_native_event(0x0219, 0x8000, now=120.0))
            self.assertEqual(w.worker.resumes, 5)
            self.assertEqual(w._replug_retries_remaining, 2)
            w.on_result(dict(absent_ev, query_id='q-cancel', outcome='cancelled'))
            self.assertEqual(w._replug_retries_remaining, 2)
            w.on_result(dict(absent_ev, query_id='q-abs-4'))
            self.assertTrue(w._replug_retry_timer.isActive())
            self.assertEqual(w._replug_retries_remaining, 1)

            conn_ev = dict(
                query_id='q-ok', mode='auto', manual=False, connected=True,
                outcome='ok', receiver=True, receiver_visibility='present',
                at=now, started_at=now, completed_at=now, elapsed_ms=12.0,
                vid_pid='373B:11D9', device_uid='hid_f1', device_id='atk_f1_v2_ultimate_8k',
                model_id='atk_f1_v2_ultimate', model_display_name='ATK F1 V2 Ultimate (8K)',
                brand='ATK', lut_profile_id='atk_f1_v2_ultimate_cycle1_v1',
                binding_state='bound', protocol_family='nordic52', verification_tier='verified',
                link_mode='wireless', link_byte=1,
                last_success={
                    'at': now, 'percent': 40, 'voltage_mv': 3845, 'voltage_raw': 3845,
                    'device_id': 'atk_f1_v2_ultimate_8k', 'device_uid': 'hid_f1',
                    'vid_pid': '373B:11D9', 'model_id': 'atk_f1_v2_ultimate',
                    'model_display_name': 'ATK F1 V2 Ultimate (8K)',
                    'lut_profile_id': 'atk_f1_v2_ultimate_cycle1_v1',
                    'binding_state': 'bound', 'protocol_family': 'nordic52',
                    'link_mode': 'wireless', 'link_byte': 1, 'query_id': 'q-ok',
                },
            )
            w.on_result(conn_ev)
            self.assertFalse(w._replug_retry_timer.isActive())
            self.assertEqual(w._replug_retries_remaining, 0)

    def test_v081_calibrated_disconnect_preserves_voltage_estimate_and_uncalibrated_stays_firmware(self):
        from dashboard import Dashboard

        now = datetime.now().astimezone()
        f1_last = {
            'at': now, 'percent': 40, 'voltage_mv': 3845, 'voltage_raw': 3845,
            'device_id': 'atk_f1_v2_ultimate_8k', 'device_uid': 'hid_test_f1',
            'vid_pid': '373B:11D9', 'model_id': 'atk_f1_v2_ultimate',
            'model_display_name': 'ATK F1 V2 Ultimate (8K)',
            'lut_profile_id': 'atk_f1_v2_ultimate_cycle1_v1',
            'binding_state': 'bound', 'protocol_family': 'nordic52',
            'link_mode': 'wireless', 'link_byte': 1, 'query_id': 'q1',
        }
        ev_f1_online = dict(
            query_id='q1', mode='auto', manual=False, connected=True,
            outcome='ok', receiver=True, receiver_visibility='present',
            at=now, started_at=now, completed_at=now, elapsed_ms=10.0,
            vid_pid='373B:11D9', device_uid='hid_test_f1', device_id='atk_f1_v2_ultimate_8k',
            model_id='atk_f1_v2_ultimate', model_display_name='ATK F1 V2 Ultimate (8K)',
            brand='ATK', lut_profile_id='atk_f1_v2_ultimate_cycle1_v1',
            binding_state='bound', protocol_family='nordic52', verification_tier='verified',
            link_mode='wireless', link_byte=1, last_success=f1_last,
        )
        ev_f1_absent = dict(
            query_id='q2', mode='auto', manual=False, connected=False,
            outcome='receiver_absent', receiver=False, receiver_visibility='absent',
            at=now, started_at=now, completed_at=now, elapsed_ms=6.0,
            vid_pid=None, device_uid=None, device_id=None,
            model_id=None, model_display_name=None,
            lut_profile_id=None, binding_state='unknown',
            last_success=f1_last,
        )

        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=False):
            # 1) Online calibrated reading -> unplug receiver must keep 42% & 电压估算
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            w.on_result(ev_f1_online)
            APP.processEvents()
            self.assertEqual(w.main_pct.text(), '42%')
            self.assertEqual(w.badge_est_type.text(), '● 电压估算')

            w.on_result(ev_f1_absent)
            APP.processEvents()
            self.assertEqual(w.main_pct.text(), '42%')
            self.assertEqual(w.badge_est_type.text(), '● 电压估算')
            self.assertEqual(w.card_brand_label.text(), 'ATK')
            self.assertEqual(w.card_model_label.text(), 'F1 V2 Ultimate (8K)')
            self.assertEqual(w.slot_state_pill.text(), '未连接')

            # 2) Cold start offline with cached calibrated F1 V2 record must also show 42% & 电压估算
            w_cold = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w_cold.tray.hide(), w_cold._cleanup_badge(), w_cold.deleteLater()))
            w_cold.on_result(ev_f1_absent)
            APP.processEvents()
            self.assertEqual(w_cold.main_pct.text(), '42%')
            self.assertEqual(w_cold.badge_est_type.text(), '● 电压估算')
            self.assertEqual(w_cold.card_brand_label.text(), 'ATK')
            self.assertEqual(w_cold.card_model_label.text(), 'F1 V2 Ultimate (8K)')

            # 3) Uncalibrated device disconnect must remain on firmware raw
            r1_last = {
                'at': now, 'percent': 65, 'voltage_mv': 3920, 'voltage_raw': 3920,
                'device_id': 'compx_373b_11df_r1', 'device_uid': 'hid_test_r1',
                'vid_pid': '373B:11DF', 'model_id': 'vxe_r1',
                'model_display_name': 'VXE R1', 'lut_profile_id': None,
                'binding_state': 'cid_mid_resolved', 'protocol_family': 'nordic52',
                'link_mode': 'wireless', 'link_byte': 1, 'query_id': 'q3',
            }
            ev_r1_online = dict(
                query_id='q3', mode='auto', manual=False, connected=True,
                outcome='ok', receiver=True, receiver_visibility='present',
                at=now, started_at=now, completed_at=now, elapsed_ms=10.0,
                vid_pid='373B:11DF', device_uid='hid_test_r1', device_id='compx_373b_11df_r1',
                model_id='vxe_r1', model_display_name='VXE R1',
                brand='VXE', lut_profile_id=None, binding_state='cid_mid_resolved',
                protocol_family='nordic52', verification_tier='catalog_only',
                link_mode='wireless', link_byte=1, last_success=r1_last,
            )
            ev_r1_absent = dict(ev_f1_absent, query_id='q4', last_success=r1_last)
            w_r1 = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w_r1.tray.hide(), w_r1._cleanup_badge(), w_r1.deleteLater()))
            w_r1.on_result(ev_r1_online)
            APP.processEvents()
            self.assertEqual(w_r1.main_pct.text(), '65%')
            self.assertEqual(w_r1.badge_est_type.text(), '● 固件原报')
            w_r1.on_result(ev_r1_absent)
            APP.processEvents()
            self.assertEqual(w_r1.main_pct.text(), '65%')
            self.assertEqual(w_r1.badge_est_type.text(), '● 固件原报')
            self.assertEqual(w_r1.card_brand_label.text(), 'VXE')
            self.assertEqual(w_r1.card_model_label.text(), 'R1')


class PendingCaptureTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=TEST_ROOT)))
        self.bindings = BindingStore(self.root / "bindings.json")
        self.registry = DeviceRegistry.load()
        self.hid_device = Mock()
        self.factory = Mock(return_value=self.hid_device)
        self.caps_probe = Mock(return_value=(None, None))

    def make_query(self, devices):
        transport = HidTransport(
            enumerate_fn=lambda: devices,
            device_factory=self.factory,
            caps_probe=self.caps_probe,
            write_delay_s=0,
        )
        return TargetQuery(
            registry=self.registry,
            transport=transport,
            binding_store=self.bindings,
            guard=lambda _: nullcontext(),
            legacy_history_probe=lambda: False,
        )

    def run_query(self, devices):
        return self.make_query(devices)("pending-test", "auto", threading.Event())

    def pending_collection(self, vendor_id=0x391D, product_id=0x1A01, path=b"pending", **extra):
        return dict(vendor_id=vendor_id, product_id=product_id, path=path, **extra)

    def test_registry_rejects_every_pairwise_overlap(self):
        registry_path = Path(__file__).resolve().parents[1] / "protocols" / "device_registry.json"
        original = registry_path.read_text(encoding="utf-8")
        self.assertEqual(len(self.registry.get_receivers(0x373B, 0x12AF)), 2)
        path = self.root / "registry.json"
        for first, second, conflict in (
            ("receivers", "pending_devices", "373B:12AF"),
            ("pending_devices", "excluded_vid_pids", "373B:2151"),
            ("receivers", "excluded_vid_pids", "373B:112D"),
        ):
            with self.subTest(first=first, second=second):
                candidate = json.loads(original)
                if second == "pending_devices":
                    # The secondary protocol entry alone must be covered.
                    candidate["receivers"].pop(conflict)
                    candidate[second][conflict.lower()] = candidate[second]["373B:1147"]
                elif first == "pending_devices":
                    candidate[first][conflict.lower()] = candidate[first]["373B:1147"]
                else:
                    candidate[second].append(conflict.lower())
                path.write_text(json.dumps(candidate), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, f"overlap.*{conflict}"):
                    DeviceRegistry.load(path)

        candidate = json.loads(original)
        candidate["receivers"]["373B:112D"]["pid"] = "0x1147"
        path.write_text(json.dumps(candidate), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "key does not match USB IDs"):
            DeviceRegistry.load(path)

    def test_all_pending_ids_deduplicate_without_open_or_reports(self):
        expected = {
            "hechi_pending": ("373B:1147", "373B:1148", "373B:1196"),
            "holtek_legacy_pending": ("373B:10D8", "373B:10EC", "373B:10F0", "373B:10F1"),
            "vgn_dragonfly3": ("391D:1A01",),
            "vgn_ryms": ("391D:1A04", "391D:1A08", "391D:1A13", "391D:1A25", "391D:1A2B", "391D:1A41"),
        }
        self.assertEqual(set(self.registry.pending_devices), {vp for ids in expected.values() for vp in ids})
        for family, ids in expected.items():
            for vid_pid in ids:
                with self.subTest(vid_pid=vid_pid):
                    vid, pid = (int(part, 16) for part in vid_pid.split(":"))
                    devices = [
                        self.pending_collection(vid, pid, b"collection-a", interface_number=1),
                        self.pending_collection(vid, pid, b"collection-b", interface_number=2),
                    ]
                    pending = self.registry.match_pending_devices([vid_pid, vid_pid.lower()])
                    self.assertEqual([entry.vid_pid for entry in pending], [vid_pid])
                    result = self.run_query(devices)
                    self.assertEqual(result["outcome"], "protocol_pending_capture")
                    self.assertEqual(result["vid_pid"], vid_pid)
                    self.assertEqual(result["protocol_family"], family)
                    self.assertEqual(result["model_display_name"], pending[0].display_name)
                    self.assertEqual(result["receiver_visibility"], "present")
                    self.assertFalse(result["connected"])
                    self.assertIsNone(result["device_uid"])
                    self.assertIsNone(result["percent"])
                    self.assertEqual(atk_query.find_unregistered_ecosystem_vid_pids(devices, self.registry), [])
        self.caps_probe.assert_not_called()
        self.factory.assert_not_called()
        self.assertEqual(self.hid_device.mock_calls, [])

    def test_four_route_priorities_keep_catalog_devices_out_of_io(self):
        pending = self.pending_collection()
        wireless = collection(b"a9-wireless", product_id=0x1178, usage_page=0xFF10,
                              usage=1, interface_number=2, input_report_length=65, feature_report_length=9)
        wired = dict(wireless, path=b"a9-wired", product_id=0x112D)
        invalid = dict(wired, feature_report_length=8)

        result = self.run_query([invalid])
        self.assertEqual((result["outcome"], result["vid_pid"]), ("interface_not_found", "373B:112D"))
        result = self.run_query([invalid, pending])
        self.assertEqual((result["outcome"], result["vid_pid"]), ("protocol_pending_capture", "391D:1A01"))
        result = self.run_query([pending, wireless, invalid])
        self.assertEqual((result["outcome"], result["vid_pid"]), ("model_confirmation_required", "373B:1178"))
        self.factory.assert_not_called()
        self.assertEqual(self.hid_device.mock_calls, [])

        response = [0x82] + [0] * 7 + [0xA9, 1] + [0] * 54
        self.hid_device.read.side_effect = [[], response]
        self.hid_device.send_feature_report.return_value = 9
        result = self.run_query([pending, wireless, wired])
        self.assertEqual((result["outcome"], result["vid_pid"], result["percent"]), ("success", "373B:112D", 41))
        self.hid_device.open_path.assert_called_once_with(wired["path"])
        self.hid_device.send_feature_report.assert_called_once()
        self.hid_device.write.assert_not_called()

    def test_pending_result_does_not_write_sample_csv(self):
        sample_path = self.root / "battery_samples.v2.csv"
        writer = Mock(wraps=store.write_sample)
        recorded = []

        def record(event):
            recorded.append(event)
            worker.request_stop()

        worker = BatteryWorker(query=self.make_query([self.pending_collection()]),
                               writer=writer, event_writer=record)
        with patch.multiple(store, APP_DIR=self.root, SAMPLES_V2_PATH=sample_path):
            worker.run()
        self.assertEqual([item["outcome"] for item in recorded], ["protocol_pending_capture"])
        self.assertFalse(recorded[0]["storage_attempted"])
        writer.assert_not_called()
        self.assertFalse(sample_path.exists())

    def test_pending_ui_and_zip_keep_readings_with_their_device(self):
        import zipfile
        from dashboard import Dashboard, PENDING_CAPTURE_HINT

        live_uid = "373b:112d:fixture-ready"
        live_event = event("ready-event")
        live_event.update(device_id=live_uid, device_uid=live_uid, vid_pid="373B:112D",
                          model_id="atk_a9_pro", model_display_name="ATK A9 Pro",
                          lut_profile_id=None, protocol_family="holtek_nano8k", link_mode="wired_usb")
        live_event["last_success"] = dict(live_event)
        row = dict(ts=live_event["at"], device_uid=live_uid, model_id="atk_a9_pro",
                   vid_pid="373B:112D", percent=95, mv=4272, source="fixture")
        self.bindings.set_binding(device_uid=live_uid, vid_pid="373B:112D",
                                  selected_model_id="atk_a9_pro", identity_basis="fixture")

        username = "PendingFixtureUser"
        hostname = "PendingFixtureHost"
        serial = "PENDING-RAW-SERIAL"
        raw_path = br"\\?\hid#vid_391d&pid_1a01#pending_private_collection"
        private_path = r"D:\PendingFixturePrivate\trace.csv"
        pending = self.pending_collection(
            path=raw_path, usage_page=0xFF01, usage=0x10, serial_number=serial,
            product_string=f"VGN {username} {hostname}", manufacturer_string=private_path,
        )
        pending_event = self.run_query([pending])
        pending_event["last_success"] = live_event["last_success"]
        pending_zip = self.root / "pending.zip"
        coexist_zip = self.root / "coexist.zip"
        after_unplug_zip = self.root / "after-unplug.zip"

        with patch("dashboard.BINDINGS_PATH", self.bindings.path), \
             patch("dashboard.read_samples", return_value=[row]) as samples, \
             patch("dashboard.TaskbarBadge.start", return_value=False), \
             patch("dashboard.QMessageBox.information") as message, \
             patch("dashboard.QFileDialog.getSaveFileName",
                   side_effect=[(str(path), "") for path in (pending_zip, coexist_zip, after_unplug_zip)]), \
             patch.dict(os.environ, {"USERNAME": username, "COMPUTERNAME": hostname}), \
             patch("hid.enumerate", return_value=[pending, dict(pending, interface_number=2)]) as enumerate_hid, \
             patch("hid.device") as hid_factory, \
             patch("protocols.hid_transport.query_hid_report_lengths", return_value=(0, 65, 9)) as metadata:
            window = Dashboard(start_worker=False)
            self.addCleanup(lambda: (window.tray.hide(), window._cleanup_badge(), window.deleteLater()))
            window.on_result(live_event)
            self.assertEqual(window.main_pct.text(), "95%")
            self.assertTrue(window.home_chart.rows)

            window.on_result(pending_event)
            window.update_clock()
            self.assertIn("Dragonfly 3 SE", window.card_model_label.text())
            self.assertEqual(window.slot_state_pill.text(), "待适配")
            self.assertIn(PENDING_CAPTURE_HINT, window.status_left.text())
            self.assertEqual((window.main_pct.text(), window.main_voltage.text()), ("--", "--"))
            self.assertFalse(window.home_chart.rows)
            self.assertIn("Dragonfly 3 SE", window.tray.toolTip())
            self.assertNotIn("95%", window.tray.toolTip())
            self.assertNotIn("4.272", window.tray.toolTip())
            self.assertNotIn("休眠", window.tray.toolTip())
            self.assertNotIn("391D", window.card_model_label.text())
            self.assertEqual([window.device_selector.itemData(i)
                              for i in range(window.device_selector.count())], [live_uid])
            self.assertFalse(window.btn_reselect_model.isEnabled())
            window._prompt_reselect_model()
            message.assert_not_called()
            samples.reset_mock()
            window.export_diagnostic_zip_action()
            samples.assert_not_called()

            window.on_result(live_event)
            self.assertTrue(window.btn_reselect_model.isEnabled())
            window.active_device_uid = "an-unrelated-selected-archive"
            second_pending = self.pending_collection(product_id=0x1A04)
            enumerate_hid.return_value = [
                pending, dict(pending, interface_number=2), second_pending,
                collection(b"ready-hid", product_id=0x112D),
            ]
            samples.reset_mock()
            window.export_diagnostic_zip_action()
            samples.assert_called_once_with(None, limit=2000, device_uid=live_uid)

            # The ready mouse can disappear before the next polling result.
            enumerate_hid.return_value.pop()
            samples.reset_mock()
            window.export_diagnostic_zip_action()
            samples.assert_not_called()
            self.assertEqual(enumerate_hid.call_count, 3)
            metadata.assert_any_call(raw_path)
            hid_factory.assert_not_called()

        for path, expected_ids, expected_count in (
            (pending_zip, ["391D:1A01"], 0),
            (coexist_zip, ["391D:1A01", "391D:1A04"], 1),
            (after_unplug_zip, ["391D:1A01", "391D:1A04"], 0),
        ):
            with self.subTest(zip=path.name), zipfile.ZipFile(path) as bundle:
                snapshot = json.loads(bundle.read("device_profile_snapshot.json"))
                manifest = json.loads(bundle.read("manifest.json"))
                self.assertEqual([item["vid_pid"] for item in snapshot["pending_devices"]], expected_ids)
                self.assertEqual(manifest["device_summary"]["pending_devices"], snapshot["pending_devices"])
                self.assertEqual(manifest["sample_count"], expected_count)
                self.assertEqual(snapshot["device_uid"], live_uid if expected_count else None)
                descriptors = json.loads(bundle.read("hid_descriptors_sanitized.json"))
                lengths = [item["feature_report_length"] for item in descriptors if item["vid_pid"] == "391D:1A01"]
                self.assertEqual(lengths, [9, 9])
                for name in bundle.namelist():
                    contents = bundle.read(name).decode("utf-8")
                    for secret in (username, hostname, serial, "pending_private_collection", "PendingFixturePrivate"):
                        self.assertNotIn(secret, contents)


class V082GhostAndNearlinkTests(unittest.TestCase):
    def test_v082_transport_drain_and_skip_async_push_frames(self):
        # 1) Pre-write drain breaks immediately on first empty read (1 read before write)
        calls = []
        class EmptyDrainDev:
            def open_path(self, p): pass
            def write(self, rep):
                calls.append(('write', rep[0]))
                return len(rep)
            def read(self, l, timeout_ms=100):
                calls.append(('read', timeout_ms, 'wrote' if any(c[0] == 'write' for c in calls) else 'pre'))
                if any(c[0] == 'write' for c in calls):
                    return packet(percent=82, voltage=4110)
                return []
            def close(self): pass

        c52 = Nordic52Codec()
        tx_empty = HidTransport(device_factory=lambda: EmptyDrainDev(), write_delay_s=0.0)
        raw, err = tx_empty.transact(
            b'fake', c52.build_request(), 17,
            drain_before_write=True,
            response_matcher=c52.make_response_matcher(),
        )
        self.assertIsNone(err)
        self.assertEqual(c52.parse_response(raw).percent, 82)
        pre_reads = [c for c in calls if c[0] == 'read' and c[2] == 'pre']
        self.assertEqual(len(pre_reads), 1)
        self.assertLessEqual(pre_reads[0][1], 30)

        # 2) Drain 2 stale frames, then skip BITMOUSE async push 0x73 & status 0x02 busy frames
        stale_1 = [0x08, 0x72, 0x00, 0x01, 0x00, 0x07, 0x01, 10] + [0] * 56
        stale_2 = [0x08, 0x73, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00] + [0] * 56
        async_73 = [0x08, 0x73, 0x00, 0x02, 0x00, 0x01, 0x01, 0x02] + [0] * 56
        busy_02 = [0x08, 0x72, 0x02, 0x00, 0x00, 0x07, 0x01, 0x00] + [0] * 56
        valid_07 = [0x08, 0x72, 0x00, 0x03, 0x00, 0x07, 0x01, 85] + [0] * 56

        class QueuedDev:
            def __init__(self, pre_q, post_q):
                self.pre_q = list(pre_q)
                self.post_q = list(post_q)
                self.wrote = False
            def open_path(self, p): pass
            def write(self, rep):
                self.wrote = True
                return len(rep)
            def read(self, l, timeout_ms=100):
                q = self.post_q if self.wrote else self.pre_q
                return q.pop(0) if q else []
            def close(self): pass

        c54 = Nordic54Codec()
        qdev = QueuedDev([stale_1, stale_2], [async_73, busy_02, valid_07])
        tx_bm = HidTransport(device_factory=lambda: qdev, write_delay_s=0.0, slice_timeout_ms=20)
        raw_bm, err_bm = tx_bm.transact(
            b'fake', c54.build_request(wired=False), 64,
            drain_before_write=True,
            response_matcher=c54.make_response_matcher(),
        )
        self.assertIsNone(err_bm)
        self.assertEqual(qdev.pre_q, [])
        self.assertEqual(qdev.post_q, [])
        self.assertEqual(c54.parse_response(raw_bm, wired=False).percent, 85)

        # 3) CompX skips async 0x0A status push on both 0x04 battery and 0x10 CID/MID queries
        push_0a = [0x08, 0x0A, 0x00, 0x00, 0x00, 0x01, 0x02, 0x00] + [0] * 9
        pkt_04 = packet(percent=73, voltage=4035)
        qdev_52 = QueuedDev([], [push_0a, pkt_04])
        tx_52 = HidTransport(device_factory=lambda: qdev_52, write_delay_s=0.0, slice_timeout_ms=20)
        raw_52, err_52 = tx_52.transact(
            b'fake', c52.build_request(), 17,
            drain_before_write=True,
            response_matcher=c52.make_response_matcher(command=0x04),
        )
        self.assertIsNone(err_52)
        self.assertEqual(c52.parse_response(raw_52).percent, 73)

    def test_v082_nordic54_bitmouse_zero_asleep_relaxed_b1_and_cid_mid_ghost(self):
        c54 = Nordic54Codec()
        # 1) pct == 0 on BITMOUSE treated as asleep (prevents false 0% low battery)
        zero_pkt = [0] * 64
        zero_pkt[0] = 0x08; zero_pkt[1] = 0x72; zero_pkt[2] = 0x00; zero_pkt[5] = 0x07; zero_pkt[6] = 1; zero_pkt[7] = 0
        r_zero = c54.parse_response(zero_pkt, wired=False)
        self.assertTrue(r_zero.asleep)
        self.assertFalse(r_zero.percent_valid)
        self.assertEqual(r_zero.failure_reason, 'device_asleep')

        # 2) Relaxed data[1] accepts vendor responses with data[1] != 0x72 while still rejecting 0x73 async push
        alt_b1 = [0] * 64
        alt_b1[0] = 0x08; alt_b1[1] = 0x00; alt_b1[2] = 0x00; alt_b1[5] = 0x07; alt_b1[6] = 1; alt_b1[7] = 88
        r_alt = c54.parse_response(alt_b1, wired=False)
        self.assertTrue(r_alt.present and r_alt.percent_valid)
        self.assertEqual(r_alt.percent, 88)
        self.assertIsNone(r_alt.voltage_mv)

        push_73 = list(alt_b1); push_73[1] = 0x73
        self.assertEqual(c54.parse_response(push_73).failure_reason, 'invalid_command')

        # 3) BITMOUSE 0x4A CID/MID request frames (wireless target=1 -> 0xCB, wired target=0 -> 0xCA)
        req_cm_wl = c54.build_cid_mid_request(wired=False)
        req_cm_wd = c54.build_cid_mid_request(wired=True)
        self.assertEqual((len(req_cm_wl), req_cm_wl[0], req_cm_wl[1], req_cm_wl[2], req_cm_wl[3], req_cm_wl[5], req_cm_wl[6], req_cm_wl[7]), (64, 0x08, 0xCB, 0x72, 0x08, 0x01, 0x4A, 0x06))
        self.assertEqual((len(req_cm_wd), req_cm_wd[1], req_cm_wd[5], req_cm_wd[6]), (64, 0xCA, 0x00, 0x4A))

        def bm_cid_mid_reply(cid: int, mid: int):
            p = [0] * 64
            p[0] = 0x08; p[1] = 0x72; p[2] = 0x00; p[5] = 0x4A; p[6] = 6; p[8] = cid
            p[9:13] = list(int(mid).to_bytes(4, 'little'))
            return p

        self.assertEqual(c54.parse_cid_mid_response(bm_cid_mid_reply(1, 3)), (1, 3))

        # 4) 373B:12EA (GEM dongle-G) & 373B:1155 resolve (1, 3) -> ATK Ghost Ultimate, cached across polls
        tmp = tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        bstore = BindingStore(Path(tmp.name) / 'b.json')

        reg = DeviceRegistry.load()
        m_1155 = reg.candidate_models_for(reg.get_receiver(0x373B, 0x1155))
        self.assertEqual([m.model_id for m in m_1155], ['bitmouse_dongle_373b_1155'])
        self.assertEqual(reg.lookup_bitmouse_cid_mid(1, 3).display_name, 'ATK Ghost Ultimate')

        for pid, serial in ((0x12EA, 'SGEM'), (0x1155, 'SL1')):
            writes = []
            class GhostBmDev:
                def __init__(self):
                    self.last_sub = None
                def open_path(self, p): pass
                def write(self, rep):
                    self.last_sub = rep[6]
                    writes.append(rep[6])
                    return len(rep)
                def read(self, l, timeout_ms=100):
                    if self.last_sub is None:
                        return []
                    if self.last_sub == 0x4A:
                        return bm_cid_mid_reply(1, 3)
                    r = [0] * 64
                    r[0] = 0x08; r[1] = 0x72; r[2] = 0x00; r[5] = 0x07; r[6] = 1; r[7] = 85
                    return r
                def close(self): pass

            devs = [dict(vendor_id=0x373B, product_id=pid, interface_number=1, usage_page=0xFF05, usage=0x0001,
                         output_report_length=64, path=f'fake-{pid:04x}'.encode(), serial_number=serial)]
            tx = HidTransport(enumerate_fn=lambda d=devs: d, device_factory=lambda: GhostBmDev(), write_delay_s=0.0, slice_timeout_ms=20)
            tq = TargetQuery(transport=tx, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)
            r1 = tq('q-bm-1', 'auto', threading.Event())
            self.assertTrue(r1['connected'])
            self.assertEqual(r1['percent'], 85)
            self.assertIsNone(r1['voltage_mv'])
            self.assertEqual(r1['cid_mid'], '1,3')
            self.assertEqual(r1['model_display_name'], 'ATK Ghost Ultimate')
            self.assertIsNone(r1['lut_profile_id'])
            self.assertEqual(r1['battery_source_mode'], 'firmware_reported')
            self.assertEqual(writes, [0x07, 0x4A])

            r2 = tq('q-bm-2', 'auto', threading.Event())
            self.assertEqual(r2['model_display_name'], 'ATK Ghost Ultimate')
            self.assertEqual(writes, [0x07, 0x4A, 0x07])  # cached 0x4A not queried again

        # 5) 0x4A timeout falls back cleanly to generic dongle name and keeps battery 85%
        class Tmo4ADev:
            last_sub = None
            def open_path(self, p): pass
            def write(self, rep):
                self.last_sub = rep[6]
                return len(rep)
            def read(self, l, timeout_ms=100):
                if self.last_sub == 0x4A or self.last_sub is None:
                    return []
                r = [0] * 64
                r[0] = 0x08; r[1] = 0x72; r[2] = 0x00; r[5] = 0x07; r[6] = 1; r[7] = 85
                return r
            def close(self): pass

        devs_tmo = [dict(vendor_id=0x373B, product_id=0x12EA, interface_number=1, usage_page=0xFF05, usage=0x0001,
                         output_report_length=64, path=b'fake-tmo-12ea', serial_number='STMO')]
        tx_tmo = HidTransport(enumerate_fn=lambda: devs_tmo, device_factory=lambda: Tmo4ADev(), read_timeout_ms=60, slice_timeout_ms=20, write_delay_s=0.0)
        res_tmo = TargetQuery(transport=tx_tmo, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)('q-tmo-4a', 'auto', threading.Event())
        self.assertTrue(res_tmo['connected'])
        self.assertEqual(res_tmo['percent'], 85)
        self.assertEqual(res_tmo['model_display_name'], 'Wireless mouse 8k dongle-G (373B:12EA)')
        self.assertIsNone(res_tmo['cid_mid'])

    def test_v082_evision_nearlink_wireless_wired_sleep_and_zero_conflict(self):
        reg = DeviceRegistry.load()
        rec_wl = reg.get_receiver(0x373B, 0x108C)
        rec_wd = reg.get_receiver(0x373B, 0x108B)
        self.assertIsNotNone(rec_wl)
        self.assertIsNotNone(rec_wd)
        self.assertEqual((rec_wl.protocol_family, rec_wl.link_role, rec_wl.hid_match.usage_page, rec_wl.hid_match.output_report_length), ('evision_nearlink', 'wireless_dongle', 0xFFB3, 64))
        self.assertEqual((rec_wd.protocol_family, rec_wd.link_role, rec_wd.hid_match.usage_page, rec_wd.hid_match.output_report_length), ('evision_nearlink', 'wired_usb', 0xFFB2, 64))

        other_vps = {r.vid_pid for r in reg.receiver_list() if r.protocol_family != 'evision_nearlink'}
        self.assertNotIn('373B:108C', other_vps)
        self.assertNotIn('373B:108B', other_vps)

        cn = NearlinkCodec()
        req1 = cn.build_request(wired=False)
        req2 = cn.build_request(wired=False)
        req_wd = cn.build_request(wired=True)
        self.assertEqual((len(req1), req1[0], req1[1], req1[2], req1[3]), (64, 0x05, 1, 0, 0x1A))
        self.assertEqual((req2[0], req2[1], req2[2], req2[3]), (0x05, 2, 0, 0x1A))
        self.assertEqual((len(req_wd), req_wd[0], req_wd[1], req_wd[2], req_wd[3]), (64, 0x04, 3, 0, 0x1A))

        # Reply does NOT need to enforce req1 seq echo; charging stays unknown, voltage stays None
        rep_wl = [0] * 64
        rep_wl[0] = 0x05; rep_wl[1] = 99; rep_wl[3] = 0x1A; rep_wl[8] = 74; rep_wl[9] = 1
        parsed_wl = cn.parse_response(rep_wl, wired=False)
        self.assertTrue(parsed_wl.present and parsed_wl.percent_valid)
        self.assertEqual(parsed_wl.percent, 74)
        self.assertIsNone(parsed_wl.voltage_mv)
        self.assertIsNone(parsed_wl.charging)
        self.assertEqual(parsed_wl.charging_state, 'unknown')

        rep_sleep = [0] * 64
        rep_sleep[0] = 0x05; rep_sleep[3] = 0xFF
        parsed_sleep = cn.parse_response(rep_sleep, wired=False)
        self.assertTrue(parsed_sleep.asleep)
        self.assertEqual(parsed_sleep.failure_reason, 'device_asleep')

        # HidP_GetCaps guard rejects non-64B collection with 0 writes; 64B wired & wireless succeed
        tmp = tempfile.TemporaryDirectory(dir=TEST_ROOT)
        self.addCleanup(tmp.cleanup)
        bstore = BindingStore(Path(tmp.name) / 'b.json')

        writes_bad = []
        class SpyBadDev:
            def open_path(self, p): writes_bad.append(('open', p))
            def write(self, rep): writes_bad.append(('write', len(rep))); return len(rep)
            def read(self, l, timeout_ms=100): return []
            def close(self): pass

        bad_108c = [dict(vendor_id=0x373B, product_id=0x108C, interface_number=1, usage_page=0xFFB3, usage=0x0001,
                         path=r'\\?\hid#vid_373b&pid_108c#32b', serial_number='SNL1')]
        tx_bad = HidTransport(enumerate_fn=lambda: bad_108c, device_factory=lambda: SpyBadDev(), caps_probe=lambda p: (32, 32))
        r_bad = TargetQuery(transport=tx_bad, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)('q-nl-bad', 'auto', threading.Event())
        self.assertFalse(r_bad['connected'])
        self.assertEqual(r_bad['outcome'], 'interface_not_found')
        self.assertEqual(writes_bad, [])

        for pid, up, rid, pct in ((0x108C, 0xFFB3, 0x05, 68), (0x108B, 0xFFB2, 0x04, 91)):
            class GoodNlDev:
                wrote = False
                def open_path(self, p): pass
                def write(self, rep):
                    self.wrote = True
                    return len(rep)
                def read(self, l, timeout_ms=100):
                    if not self.wrote:
                        return []
                    buf = [0] * 64
                    buf[0] = rid; buf[3] = 0x1A; buf[8] = pct; buf[9] = 1
                    return buf
                def close(self): pass

            dev_nl = [dict(vendor_id=0x373B, product_id=pid, interface_number=1, usage_page=up, usage=0x0001,
                           output_report_length=64, path=f'fake-{pid:04x}'.encode(), serial_number=f'SNL{pid:04X}')]
            tx_ok = HidTransport(enumerate_fn=lambda d=dev_nl: d, device_factory=lambda: GoodNlDev(), write_delay_s=0.0, slice_timeout_ms=20)
            res_ok = TargetQuery(transport=tx_ok, guard=lambda *a: nullcontext(), binding_store=bstore, legacy_history_probe=lambda: False)(f'q-nl-{pid:04x}', 'auto', threading.Event())
            self.assertTrue(res_ok['connected'])
            self.assertEqual(res_ok['percent'], pct)
            self.assertEqual(res_ok['protocol_family'], 'evision_nearlink')
            self.assertIsNone(res_ok['voltage_mv'])
            self.assertIsNone(res_ok['charging'])
            self.assertEqual(res_ok['charging_state'], 'unknown')

    def test_v082_no_voltage_ui_fixes_and_three_state_no_regression(self):
        from PySide6.QtGui import QImage
        from dashboard import Dashboard

        now = datetime.now().astimezone()
        sample_no_mv = [
            dict(ts=now - timedelta(minutes=20), percent=20, mv=None, source='V0.8', query_id='s1', query_mode='auto',
                 device_uid='hid_ghost', model_id='bitmouse_cid_1_3', protocol_family='nordic54', link_mode='wireless_dongle'),
            dict(ts=now, percent=15, mv=None, source='V0.8', query_id='s2', query_mode='auto',
                 device_uid='hid_ghost', model_id='bitmouse_cid_1_3', protocol_family='nordic54', link_mode='wireless_dongle'),
        ]
        sample_compx_mv = [
            dict(ts=now - timedelta(minutes=20), percent=80, mv=4150, source='V0.8', query_id='c1', query_mode='auto',
                 device_uid='hid_z1', model_id='atk_z1_ultimate_2', protocol_family='nordic52', link_mode='wireless_dongle'),
            dict(ts=now, percent=75, mv=4120, source='V0.8', query_id='c2', query_mode='auto',
                 device_uid='hid_z1', model_id='atk_z1_ultimate_2', protocol_family='nordic52', link_mode='wireless_dongle'),
        ]

        # 1) No-voltage BITMOUSE Ghost: ring sub empty, no '电压待获取', low-battery alert clean, chart legend & table clean, tray tooltip concise
        with patch('dashboard.read_samples', return_value=sample_no_mv), \
             patch('dashboard.TaskbarBadge.start', return_value=False):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            last_no_mv = {
                'at': now, 'percent': 15, 'voltage_mv': None, 'voltage_raw': None,
                'device_id': 'hid_ghost', 'device_uid': 'hid_ghost', 'vid_pid': '373B:12EA',
                'model_id': 'bitmouse_cid_1_3', 'model_display_name': 'ATK Ghost Ultimate',
                'lut_profile_id': None, 'binding_state': 'cid_mid_resolved',
                'protocol_family': 'nordic54', 'link_mode': 'wireless_dongle', 'link_byte': 0, 'query_id': 's2',
            }
            ev_no_mv = dict(
                query_id='s2', mode='auto', manual=False, connected=True, outcome='success',
                receiver=True, receiver_visibility='present', at=now, started_at=now, completed_at=now,
                elapsed_ms=8.0, vid_pid='373B:12EA', device_uid='hid_ghost', device_id='hid_ghost',
                model_id='bitmouse_cid_1_3', model_display_name='ATK Ghost Ultimate', brand='ATK',
                lut_profile_id=None, binding_state='cid_mid_resolved', protocol_family='nordic54',
                verification_tier='catalog_only', link_mode='wireless_dongle', link_byte=0, last_success=last_no_mv,
            )
            with patch.object(w.tray, 'isVisible', return_value=True), \
                 patch.object(w.tray, 'showMessage') as mock_msg:
                w.on_result(ev_no_mv)
                APP.processEvents()
                mock_msg.assert_called_once()
                msg_body = mock_msg.call_args[0][1]
                self.assertIn('当前电量 15%（固件原报）', msg_body)
                self.assertNotIn('电压估算', msg_body)

            self.assertEqual(w.main_pct.text(), '15%')
            self.assertEqual(w.main_voltage.text(), '--')
            self.assertEqual(w.ring_widget.sub_text, '')
            self.assertFalse(w.history_chart.show_firmware)
            self.assertEqual(w.history_legend.text(), '— 固件电量   ■ 休眠空窗')
            self.assertEqual(w.table.item(0, 1).text(), '—')
            self.assertIn('固件电量 15%', w.tray.toolTip())
            self.assertIn('无电压字段', w.tray.toolTip())
            self.assertNotIn('原始电压 —', w.tray.toolTip())

            w.home_mode_seg.set_current('mv', emit_signal=True)
            APP.processEvents()
            img_ring = QImage(220, 220, QImage.Format.Format_ARGB32)
            w.ring_widget.render(img_ring)
            img_chart = QImage(640, 240, QImage.Format.Format_ARGB32)
            w.home_chart.render(img_chart)

        # 2) Uncalibrated CompX with voltage (e.g. Z1 Ultimate 2.0): keeps live 4.120 V display & voltage curve
        with patch('dashboard.read_samples', return_value=sample_compx_mv), \
             patch('dashboard.TaskbarBadge.start', return_value=False):
            w2 = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w2.tray.hide(), w2._cleanup_badge(), w2.deleteLater()))
            last_mv = {
                'at': now, 'percent': 75, 'voltage_mv': 4120, 'voltage_raw': 4120,
                'device_id': 'hid_z1', 'device_uid': 'hid_z1', 'vid_pid': '373B:1278',
                'model_id': 'atk_z1_ultimate_2', 'model_display_name': 'ATK Z1 Ultimate 2.0',
                'lut_profile_id': None, 'binding_state': 'single_candidate',
                'protocol_family': 'nordic52', 'link_mode': 'wireless_dongle', 'link_byte': 1, 'query_id': 'c2',
            }
            ev_mv = dict(
                query_id='c2', mode='auto', manual=False, connected=True, outcome='success',
                receiver=True, receiver_visibility='present', at=now, started_at=now, completed_at=now,
                elapsed_ms=8.0, vid_pid='373B:1278', device_uid='hid_z1', device_id='hid_z1',
                model_id='atk_z1_ultimate_2', model_display_name='ATK Z1 Ultimate 2.0', brand='ATK',
                lut_profile_id=None, binding_state='single_candidate', protocol_family='nordic52',
                verification_tier='catalog_only', link_mode='wireless_dongle', link_byte=1, last_success=last_mv,
            )
            w2.on_result(ev_mv)
            APP.processEvents()
            self.assertEqual(w2.main_pct.text(), '75%')
            self.assertEqual(w2.main_voltage.text(), '4.120 V')
            self.assertEqual(w2.badge_est_type.text(), '● 固件原报')
            self.assertEqual(w2.ring_widget.sub_text, '固件原报')
            self.assertIn('4.120 V (4120 mV)', w2.tray.toolTip())
            w2.home_mode_seg.set_current('mv', emit_signal=True)
            APP.processEvents()
            img_z1 = QImage(640, 240, QImage.Format.Format_ARGB32)
            w2.home_chart.render(img_z1)
            self.assertTrue(len(w2.home_chart._plot_points) >= 2)

        # 3) Calibrated F1 V2 Ultimate remains unchanged (15-point LUT 42% & 3.845 V)
        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=False):
            w3 = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w3.tray.hide(), w3._cleanup_badge(), w3.deleteLater()))
            last_f1 = {
                'at': now, 'percent': 40, 'voltage_mv': 3845, 'voltage_raw': 3845,
                'device_id': 'atk_f1_v2_ultimate_8k', 'device_uid': 'hid_f1', 'vid_pid': '373B:11D9',
                'model_id': 'atk_f1_v2_ultimate', 'model_display_name': 'ATK F1 V2 Ultimate (8K)',
                'lut_profile_id': 'atk_f1_v2_ultimate_cycle1_v1', 'binding_state': 'bound',
                'protocol_family': 'nordic52', 'link_mode': 'wireless_dongle', 'link_byte': 1, 'query_id': 'f1',
            }
            ev_f1 = dict(
                query_id='f1', mode='auto', manual=False, connected=True, outcome='success',
                receiver=True, receiver_visibility='present', at=now, started_at=now, completed_at=now,
                elapsed_ms=8.0, vid_pid='373B:11D9', device_uid='hid_f1', device_id='atk_f1_v2_ultimate_8k',
                model_id='atk_f1_v2_ultimate', model_display_name='ATK F1 V2 Ultimate (8K)', brand='ATK',
                lut_profile_id='atk_f1_v2_ultimate_cycle1_v1', binding_state='bound', protocol_family='nordic52',
                verification_tier='verified', link_mode='wireless_dongle', link_byte=1, last_success=last_f1,
            )
            w3.on_result(ev_f1)
            APP.processEvents()
            self.assertEqual(w3.main_pct.text(), '42%')
            self.assertEqual(w3.main_voltage.text(), '3.845 V')
            self.assertEqual(w3.badge_est_type.text(), '● 电压估算')
            self.assertIn('电压估算 42%', w3.tray.toolTip())
            self.assertIn('固件原报 40%', w3.tray.toolTip())

        self.assertNotIn('电压待获取', Path('ui_theme.py').read_text(encoding='utf-8'))


class TaskbarBadgeDesktopAndZOrderTests(unittest.TestCase):
    def test_desktop_shell_and_wallpaper_not_misclassified_as_fullscreen(self):
        from taskbar_badge import should_hide_for_fullscreen
        mon = (0, 0, 2560, 1440)
        desktop_classes = (
            '',
            'WorkerW',
            'Progman',
            'SHELLDLL_DefView',
            'SysListView32',
            'Shell_TrayWnd',
            'Shell_SecondaryTrayWnd',
            'NotifyIconOverflowWindow',
            'XamlExplorerHostIslandWindow',
        )
        for cls in desktop_classes:
            for quns in (1, 2):
                self.assertFalse(
                    should_hide_for_fullscreen(mon, cls, mon, quns),
                    f'{cls!r} with quns={quns} must not hide badge',
                )
        # Dynamic wallpaper / WorkerW child window spanning full monitor with QUNS_BUSY=2
        self.assertFalse(
            should_hide_for_fullscreen(
                mon, 'CefBrowserWindow', mon, 2,
                fg_ancestor_classes=('WorkerW',),
            )
        )
        self.assertFalse(
            should_hide_for_fullscreen(
                mon, 'SDL_app', mon, 2,
                fg_is_desktop_or_shell=True,
            )
        )
        # Fullscreen window on secondary monitor (not taskbar monitor) with QUNS_BUSY=2
        self.assertFalse(
            should_hide_for_fullscreen(
                (2560, 0, 5120, 1440), 'Chrome_WidgetWin_1', mon, 2,
                fg_on_taskbar_monitor=False,
            )
        )
        # Real fullscreen browser/game/presentation mode still hides badge
        self.assertTrue(should_hide_for_fullscreen(mon, 'Chrome_WidgetWin_1', mon, 2))
        self.assertTrue(should_hide_for_fullscreen((100, 100, 800, 600), 'SomeGame', mon, 3))
        self.assertTrue(should_hide_for_fullscreen(None, '', mon, 4))

    def test_zorder_helper_and_sync_reasserts_topmost_and_autohide_hides(self):
        import taskbar_badge
        from taskbar_badge import TaskbarBadge, is_badge_above_tray_in_zorder

        # Chain (top -> bottom): 10 (badge) -> ... 80 windows ... -> 100 (tray) -> 200
        prev_above = {100: 99, 10: 0}
        for i in range(99, 10, -1):
            prev_above[i] = i - 1
        self.assertTrue(is_badge_above_tray_in_zorder(10, 100, lambda h: prev_above.get(h, 0)))

        # Tray moved above badge (tray -> ... -> 0 without encountering 10)
        prev_below = {100: 50, 50: 0, 10: 100}
        self.assertFalse(is_badge_above_tray_in_zorder(10, 100, lambda h: prev_below.get(h, 0)))

        b = TaskbarBadge(enabled=True)
        self.addCleanup(b.destroy)
        self.assertTrue(b.start())
        geo = {
            'tray_hwnd': 100,
            'tray_rect': (0, 1380, 2560, 1440),
            'notify_rect': (2200, 1380, 2560, 1440),
            'rebar_rect': (1143, 1380, 1308, 1440),
            'dpi': 120,
            'mon_rect': (0, 0, 2560, 1440),
            'fg_rect': (0, 0, 2560, 1440),
            'fg_class': 'WorkerW',
            'fg_is_desktop_or_shell': True,
            'fg_ancestor_classes': (),
            'fg_on_taskbar_monitor': True,
            'quns_state': 2,
        }
        with patch.object(b, '_probe_taskbar_geometry', return_value=geo), \
             patch.object(b, '_needs_topmost_reassert', return_value=False):
            b.update_state(66, stale=False, tooltip_text='66%')
            self.assertTrue(b._visible)

        # Simulate Shell_TrayWnd rising above badge on next sync with unchanged rect/render_key
        with patch.object(b, '_probe_taskbar_geometry', return_value=geo), \
             patch.object(b, '_needs_topmost_reassert', return_value=True), \
             patch.object(taskbar_badge._user32, 'SetWindowPos', return_value=1) as mock_swp:
            b.sync()
            self.assertTrue(b._visible)
            mock_swp.assert_called_once()
            args = mock_swp.call_args[0]
            self.assertEqual(args[1], taskbar_badge._HWND_TOPMOST)
            self.assertEqual(args[6], taskbar_badge._SWP_NOACTIVATE | taskbar_badge._SWP_SHOWWINDOW)

        # Auto-hide taskbar slid off bottom edge must still hide badge
        autohide_geo = dict(geo, tray_rect=(0, 1438, 2560, 1486))
        with patch.object(b, '_probe_taskbar_geometry', return_value=autohide_geo):
            b.sync()
            self.assertFalse(b._visible)

    def test_dashboard_hide_nudges_badge_without_hiding_or_destroying_it(self):
        from dashboard import Dashboard
        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=True):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            self.assertIsNotNone(w.badge)
            with patch.object(w.badge, 'nudge_topmost') as mock_nudge, \
                 patch.object(w.badge, 'destroy') as mock_destroy, \
                 patch.object(w.badge, '_hide_window') as mock_hide:
                w.show()
                APP.processEvents()
                w.hide()
                APP.processEvents()
                mock_nudge.assert_called()
                mock_destroy.assert_not_called()
                mock_hide.assert_not_called()


class TaskbarBadgeCustomPositionTests(unittest.TestCase):
    def test_auto_unchanged_and_custom_clamping_and_hit_pad(self):
        from taskbar_badge import compute_badge_rect, render_badge_image

        tray = (0, 1380, 2560, 1440)
        notify = (2200, 1380, 2560, 1440)
        rebar = (1143, 1380, 1308, 1440)

        # 1) auto mode unchanged (immediately left of TrayNotifyWnd with 5*scale gap)
        auto_rect = compute_badge_rect(tray, notify, rebar, 88, 44, dpi=120, position_mode='auto', custom_x=400)
        self.assertEqual(auto_rect, (2200 - round(5 * 1.25) - 88, 1380 + (60 - 44) // 2, 88, 44))

        # 2) custom mode places at tray_l + round(custom_x * scale), vertically centered, independent of rebar
        custom_rect = compute_badge_rect(tray, notify, rebar, 88, 44, dpi=120, position_mode='custom', custom_x=400)
        self.assertEqual(custom_rect, (0 + round(400 * 1.25), 1380 + (60 - 44) // 2, 88, 44))

        # 3) out-of-bounds custom_x safely clamped inside [tray_l + margin, tray_r - badge_w - margin]
        margin = max(2, round(4 * 1.25))  # 5
        left_clamped = compute_badge_rect(tray, notify, rebar, 88, 44, dpi=120, position_mode='custom', custom_x=-500)
        right_clamped = compute_badge_rect(tray, notify, rebar, 88, 44, dpi=120, position_mode='custom', custom_x=99999)
        self.assertEqual(left_clamped[0], 0 + margin)
        self.assertEqual(right_clamped[0], 2560 - 88 - margin)

        # 4) unlocked dashed-guide render still preserves full-canvas alpha >= 1 hit pad
        img = render_badge_image(72, stale=False, light_theme=True, hovered=False, drag_unlocked=True, dpi=120)
        for pt in ((0, 0), (img.width() - 1, 0), (0, img.height() - 1), (img.width() - 1, img.height() - 1)):
            self.assertGreaterEqual(img.pixelColor(*pt).alpha(), 1)

    def test_custom_position_persistence_reload_and_reset(self):
        from dashboard import Dashboard

        s = isolated_settings('PersonalTools', 'ATKBatteryMonitorV02')
        s.remove('badge_position_mode')
        s.remove('badge_custom_x')
        s.sync()
        self.addCleanup(lambda: (s.remove('badge_position_mode'), s.remove('badge_custom_x'), s.sync()))

        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=True):
            w = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w.tray.hide(), w._cleanup_badge(), w.deleteLater()))
            self.assertEqual(w.badge.position_mode, 'auto')
            self.assertFalse(w.badge.drag_unlocked)
            self.assertEqual(w.badge_pos_mode_pill.text(), '自动默认')

            # Fine-tune offset via Settings spinbox
            w.badge_pos_spin.setValue(420)
            APP.processEvents()
            self.assertEqual(w.badge.position_mode, 'custom')
            self.assertEqual(w.badge.custom_x, 420)
            self.assertEqual(w.badge_pos_mode_pill.text(), '自定义')
            self.assertEqual(str(w.settings.value('badge_position_mode')), 'custom')
            self.assertEqual(int(w.settings.value('badge_custom_x')), 420)

        # Cold-start reload restores saved custom offset while remaining locked by default
        with patch('dashboard.read_samples', return_value=[]), \
             patch('dashboard.TaskbarBadge.start', return_value=True):
            w2 = Dashboard(start_worker=False)
            self.addCleanup(lambda: (w2.tray.hide(), w2._cleanup_badge(), w2.deleteLater()))
            self.assertEqual(w2.badge.position_mode, 'custom')
            self.assertEqual(w2.badge.custom_x, 420)
            self.assertFalse(w2.badge.drag_unlocked)
            self.assertEqual(w2.badge_pos_spin.value(), 420)
            self.assertEqual(w2.badge_pos_mode_pill.text(), '自定义')

            # Reset restores auto mode and clears custom setting
            w2.reset_badge_position()
            APP.processEvents()
            self.assertEqual(w2.badge.position_mode, 'auto')
            self.assertIsNone(w2.badge.custom_x)
            self.assertEqual(w2.badge_pos_mode_pill.text(), '自动默认')
            self.assertEqual(str(w2.settings.value('badge_position_mode')), 'auto')
            self.assertIsNone(w2.settings.value('badge_custom_x'))

    def test_locked_click_vs_unlocked_drag_and_sync_pause(self):
        import taskbar_badge
        from taskbar_badge import TaskbarBadge

        clicks = []
        pos_updates = []
        b = TaskbarBadge(
            enabled=True,
            on_left_click=lambda: clicks.append(True),
            on_position_changed=lambda m, x: pos_updates.append((m, x)),
        )
        self.addCleanup(b.destroy)
        self.assertTrue(b.start())

        geo = {
            'tray_hwnd': 0,
            'tray_rect': (0, 1380, 2560, 1440),
            'notify_rect': (2200, 1380, 2560, 1440),
            'rebar_rect': (1143, 1380, 1308, 1440),
            'dpi': 96,
            'mon_rect': (0, 0, 2560, 1440),
            'fg_rect': (0, 0, 1000, 800),
            'fg_class': 'Notepad',
            'quns_state': 1,
        }
        with patch.object(b, '_probe_taskbar_geometry', return_value=geo):
            b.update_state(80, stale=False, tooltip_text='80%')
            start_rect = b._last_rect
            self.assertIsNotNone(start_rect)

            # 1) Locked: left click triggers on_left_click and does NOT enter drag mode
            b._handle_win32_message(b._hwnd, taskbar_badge._WM_LBUTTONDOWN, 0, 0)
            self.assertFalse(b._dragging)
            b._handle_win32_message(b._hwnd, taskbar_badge._WM_LBUTTONUP, 0, 0)
            APP.processEvents()
            self.assertEqual(len(clicks), 1)
            self.assertEqual(pos_updates, [])

            # 2) Unlocked: drag horizontally, sync() skips while dragging, release commits custom position without opening window
            b.set_drag_unlocked(True)
            cursor_seq = iter([start_rect[0] + 10, start_rect[0] + 10 - 500])
            with patch.object(b, '_get_cursor_screen_x', side_effect=lambda: next(cursor_seq)), \
                 patch.object(taskbar_badge._user32, 'SetCapture', return_value=b._hwnd), \
                 patch.object(taskbar_badge._user32, 'ReleaseCapture', return_value=1), \
                 patch.object(taskbar_badge._user32, 'SetWindowPos', return_value=1) as mock_swp:
                b._handle_win32_message(b._hwnd, taskbar_badge._WM_LBUTTONDOWN, 0, 0)
                self.assertTrue(b._dragging)
                b._handle_win32_message(b._hwnd, taskbar_badge._WM_MOUSEMOVE, 0, 0)
                dragged_rect = b._last_rect
                self.assertEqual(dragged_rect[0], start_rect[0] - 500)
                mock_swp.assert_called()
                self.assertTrue(bool(mock_swp.call_args[0][6] & taskbar_badge._SWP_NOACTIVATE))

                # Periodic sync() while dragging must not overwrite live drag coordinates
                b._last_rect = dragged_rect
                b.sync()
                self.assertEqual(b._last_rect, dragged_rect)

                b._handle_win32_message(b._hwnd, taskbar_badge._WM_LBUTTONUP, 0, 0)
                APP.processEvents()
                self.assertFalse(b._dragging)
                self.assertEqual(len(clicks), 1)
                self.assertEqual(pos_updates, [('custom', start_rect[0] - 500)])


if __name__=='__main__':
    unittest.main(verbosity=2)
