use rust_linux_native::{Error, Machine};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};

#[test]
fn tcp_echo_direct_and_published_then_closed() -> Result<(), Error> {
    let vm = Machine::new()?;
    let mut service = vm
        .command("nc")
        .args(["-lk", "-p", "8200", "-e", "/bin/cat"])
        .spawn()?;
    let timeout = Duration::from_secs(5);
    vm.wait_for_tcp(8200, timeout)?;
    let mut stream = vm.dial_tcp(8200, timeout)?;
    stream.set_timeout(Some(timeout));
    stream.write_all(b"hello")?;
    let mut reply = [0; 5];
    stream.read_exact(&mut reply)?;
    assert_eq!(&reply, b"hello");
    drop(stream);
    let published = vm.publish_tcp("127.0.0.1:0", 8200)?;
    let addr = published.local_addr();
    let mut conn = TcpStream::connect(addr)?;
    conn.set_read_timeout(Some(timeout))?;
    conn.write_all(b"world")?;
    conn.read_exact(&mut reply)?;
    assert_eq!(&reply, b"world");
    drop(published);
    drop(conn);
    let _listener = TcpListener::bind(addr)?;
    service.kill()?;
    service.wait()?;
    Ok(())
}
