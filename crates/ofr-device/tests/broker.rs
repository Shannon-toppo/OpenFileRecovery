//! 権限分離の試作: 管理者側と利用者側のやり取り。プロセスは分けず、通信だけを確かめる。

use std::any::Any;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ofr_device::broker::{Backend, Client, serve};
use ofr_device::{
    Device, DeviceError, LockFailure, MockDevice, Result, ScsiOptions, TimeoutDevice,
};

struct Mock {
    dropped: Arc<AtomicBool>,
}

struct Tracked(TimeoutDevice, Arc<AtomicBool>);

impl Drop for Tracked {
    fn drop(&mut self) {
        self.1.store(true, Ordering::SeqCst);
    }
}

impl Device for Tracked {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.0.read_at(offset, buf)
    }
    fn len(&self) -> u64 {
        self.0.len()
    }
    fn block_size(&self) -> u32 {
        self.0.block_size()
    }
    fn info(&self) -> &ofr_device::DeviceInfo {
        self.0.info()
    }
    fn reopen(&self) -> Result<bool> {
        self.0.reopen()
    }
}

impl Backend for Mock {
    fn open(
        &mut self,
        id: &str,
        timeout: Option<(Duration, u32)>,
        _scsi: Option<ScsiOptions>,
    ) -> Result<Box<dyn Device>> {
        if id != "mock" {
            return Err(DeviceError::NotFound(id.to_string()));
        }
        let (timeout, max) = timeout.expect("制限時間が届いていない");
        let device = TimeoutDevice::new(
            Box::new(|| {
                Ok(Box::new(
                    MockDevice::builder(1 << 20)
                        .pattern()
                        .bad_range(4096, 512)
                        .build(),
                ))
            }),
            timeout,
            max,
        )?;
        Ok(Box::new(Tracked(device, Arc::clone(&self.dropped))))
    }

    fn unmount(&mut self, id: &str) -> Result<(Box<dyn Any>, Vec<LockFailure>)> {
        Err(DeviceError::NotFound(id.to_string()))
    }

    fn probe_scsi(&mut self, _id: &str, _options: ScsiOptions) -> Result<String> {
        Ok("probe".to_string())
    }
}

fn connect(
    dropped: Arc<AtomicBool>,
) -> (Arc<Client>, std::thread::JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let user = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, _) = listener.accept().unwrap();
    let _ = (user.set_nodelay(true), server.set_nodelay(true));
    let thread = std::thread::spawn(move || {
        let input = server.try_clone().unwrap();
        serve(input, server, &mut Mock { dropped })
    });
    let client = Arc::new(Client::new(user.try_clone().unwrap(), user));
    (client, thread)
}

#[test]
fn reads_the_same_bytes_and_errors_as_a_local_device() {
    let dropped = Arc::new(AtomicBool::new(false));
    let (client, server) = connect(Arc::clone(&dropped));
    let local = MockDevice::builder(1 << 20)
        .pattern()
        .bad_range(4096, 512)
        .build();
    let remote = client
        .open("mock", Some((Duration::from_secs(5), 3)), None)
        .unwrap();

    assert_eq!(remote.len(), local.len());
    assert_eq!(remote.block_size(), local.block_size());
    assert_eq!(remote.info(), local.info());
    for (at, len) in [(0, 512), (100, 7), (8192, 500_000), ((1 << 20) - 10, 100)] {
        let (mut a, mut b) = (vec![0; len], vec![0; len]);
        assert_eq!(
            remote.read_at(at, &mut a).unwrap(),
            local.read_at(at, &mut b).unwrap()
        );
        assert_eq!(a, b);
    }
    assert_eq!(remote.read_at(1 << 20, &mut [0; 8]).unwrap(), 0);

    // 不良セクタは種類ごと届き、そのあとも読み続けられる。
    let e = remote.read_at(4096, &mut [0; 512]).unwrap_err();
    assert!(e.is_media(), "{e:?}");
    assert!(remote.reopen().unwrap());
    remote.read_exact_at(0, &mut [0; 512]).unwrap();

    drop(remote);
    assert!(dropped.load(Ordering::SeqCst), "閉じても開いたまま");
    drop(client);
    server.join().unwrap().unwrap();
}

#[test]
fn refused_requests_do_not_end_the_session() {
    let (client, server) = connect(Arc::default());
    for _ in 0..2 {
        let e = client.open("/etc/passwd", None, None).unwrap_err();
        assert!(matches!(e, DeviceError::NotFound(_)), "{e:?}");
    }
    client
        .open("mock", Some((Duration::from_secs(5), 3)), None)
        .unwrap();
    drop(client);
    server.join().unwrap().unwrap();
}

#[test]
fn malformed_requests_end_the_session() {
    let mut mock = Mock {
        dropped: Arc::default(),
    };
    for request in [
        &[0u8, 0, 0, 0][..],
        &[255, 255, 255, 255, 1],
        &[1, 0, 0, 0, 99],
        &[1, 0, 0, 0, 1],
        // 開いていないハンドルの読み込み。
        &[
            18, 0, 0, 0, 2, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
        ],
        // 上限を超える長さの読み込み。
        &[
            18, 0, 0, 0, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255,
        ],
    ] {
        let mut out = Vec::new();
        assert!(serve(request, &mut out, &mut mock).is_err(), "{request:?}");
        assert!(out.is_empty());
    }
}
