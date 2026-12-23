/*
A channel's remote address must be an IP address (RTP-43). A hostname is
refused with an error the caller sees, rather than resolved: before, a channel
given one opened with nowhere to send, and nothing said so.

An IPv6 address is sent to (RTP-44): the channel's sockets are dual-stack.
Before, they were bound to 0.0.0.0, so an IPv6 remote was taken and got
nothing. The IPv6 tests need ::1, which a container whose network has no IPv6
lacks; there they are skipped.

Unless a test says otherwise, the endpoints here only listen and never send,
so a packet reaching one was sent to the remote the channel was given, not to
a source it latched.
*/

const expect = require( "chai" ).expect
const dgram = require( "dgram" )

const prtp = require( "../../index.js" ).projectrtp
const message = require( "../../lib/message.js" )
const mocknode = require( "../mock/mocknode.js" )
const mockserver = require( "../mock/mockproxyserver.js" )

const tonefile = "/tmp/projectrtpremoteaddress.wav"

/**
 * @param { number } ms
 * @returns { Promise< void > }
 */
function wait( ms ) {
  return new Promise( ( r ) => setTimeout( r, ms ) )
}

/**
 * A UDP endpoint that counts what reaches it.
 * @param { "udp4" | "udp6" } [ family ]
 * @param { string } [ address ]
 */
async function listener( family = "udp4", address = "127.0.0.1" ) {
  const sock = dgram.createSocket( family )
  let count = 0
  sock.on( "message", () => count++ )
  await new Promise( ( resolve, reject ) => {
    sock.once( "error", reject )
    sock.bind( 0, address, () => resolve( undefined ) )
  } )
  return {
    "port": sock.address().port,
    "received": () => count,
    "close": () => sock.close()
  }
}

/**
 * Whether ::1 can be used here.
 * @returns { Promise< boolean > }
 */
async function hasloopback6() {
  try {
    const ep = await listener( "udp6", "::1" )
    ep.close()
    return true
  } catch {
    return false
  }
}

/**
 * One 20 mS PCMU packet.
 * @param { number } sn
 * @returns { Buffer }
 */
function rtppacket( sn ) {
  const header = Buffer.alloc( 12 )
  header[ 0 ] = 0x80
  header.writeUInt16BE( sn & 0xffff, 2 )
  header.writeUInt32BE( ( sn * 160 ) >>> 0, 4 )
  header.writeUInt32BE( 0x44, 8 )
  return Buffer.concat( [ header, Buffer.alloc( 160 ).fill( 0xff ) ] )
}

/**
 * Close a local channel and wait for its close event.
 * @param { object } chan
 */
async function closechannel( chan ) {
  const closed = new Promise( ( r ) => chan.em.once( "close", r ) )
  chan.close()
  await closed
}

/**
 * Open a local channel; resolve to what it opened or how it failed.
 * @param { object } remote
 * @returns { Promise< { chan?: object, err?: Error } > }
 */
async function tryopen( remote ) {
  try {
    return { "chan": await prtp.openchannel( { remote } ) }
  } catch( err ) {
    return { err }
  }
}

describe( "channel remote address", function() {

  before( () => {
    prtp.tone.generate( "400*0.5:1000", tonefile )
  } )

  it( "an IPv4 remote gets the channel's audio", async function() {
    this.timeout( 3000 )
    this.slow( 1500 )

    const ep = await listener()
    const chan = await prtp.openchannel( { "remote": { "address": "127.0.0.1", "port": ep.port, "codec": 0 } } )
    expect( chan.play( { "loop": true, "files": [ { "wav": tonefile } ] } ) ).to.be.true
    await wait( 500 )
    await closechannel( chan )
    ep.close()

    expect( ep.received() ).to.be.above( 10 )
  } )

  it( "remote() moves an IPv4 remote and returns true", async function() {
    this.timeout( 3000 )
    this.slow( 1500 )

    const a = await listener()
    const b = await listener()
    const chan = await prtp.openchannel( { "remote": { "address": "127.0.0.1", "port": a.port, "codec": 0 } } )
    expect( chan.play( { "loop": true, "files": [ { "wav": tonefile } ] } ) ).to.be.true
    await wait( 300 )
    expect( chan.remote( { "address": "127.0.0.1", "port": b.port, "codec": 0 } ) ).to.be.true
    const ata = a.received()
    await wait( 300 )
    await closechannel( chan )
    a.close()
    b.close()

    expect( ata ).to.be.above( 5 )
    expect( b.received() ).to.be.above( 5 )
  } )

  it( "an IPv6 remote is taken by openchannel and remote()", async function() {
    const chan = await prtp.openchannel( { "remote": { "address": "::1", "port": 20000, "codec": 0 } } )
    expect( chan.remote( { "address": "2001:db8::5", "port": 20002, "codec": 0 } ) ).to.be.true
    expect( chan.remote( { "address": "::ffff:127.0.0.1", "port": 20002, "codec": 0 } ) ).to.be.true
    await closechannel( chan )
  } )

  it( "an IPv6 remote gets the channel's audio", async function() {
    if( !await hasloopback6() ) this.skip()
    this.timeout( 3000 )
    this.slow( 1500 )

    const ep = await listener( "udp6", "::1" )
    const chan = await prtp.openchannel( { "remote": { "address": "::1", "port": ep.port, "codec": 0 } } )
    expect( chan.play( { "loop": true, "files": [ { "wav": tonefile } ] } ) ).to.be.true
    await wait( 500 )
    await closechannel( chan )
    ep.close()

    expect( ep.received() ).to.be.above( 10 )
  } )

  it( "remote() moves an IPv4 remote to an IPv6 one", async function() {
    if( !await hasloopback6() ) this.skip()
    this.timeout( 3000 )
    this.slow( 1500 )

    const a = await listener()
    const b = await listener( "udp6", "::1" )
    const chan = await prtp.openchannel( { "remote": { "address": "127.0.0.1", "port": a.port, "codec": 0 } } )
    expect( chan.play( { "loop": true, "files": [ { "wav": tonefile } ] } ) ).to.be.true
    await wait( 300 )
    expect( chan.remote( { "address": "::1", "port": b.port, "codec": 0 } ) ).to.be.true
    const ata = a.received()
    await wait( 300 )
    await closechannel( chan )
    a.close()
    b.close()

    expect( ata ).to.be.above( 5 )
    expect( b.received() ).to.be.above( 5 )
  } )

  /* Linux delivers a send to ::ffff:127.0.0.1 from a dual-stack socket too,
     so this shows a mapped remote gets audio; that it is taken as IPv4 is
     pinned by the Rust test remote_ip_takes_ipv4_and_ipv6 */
  it( "an IPv4-mapped remote gets the channel's audio", async function() {
    this.timeout( 3000 )
    this.slow( 1500 )

    const ep = await listener()
    const chan = await prtp.openchannel( { "remote": { "address": "::ffff:127.0.0.1", "port": ep.port, "codec": 0 } } )
    expect( chan.play( { "loop": true, "files": [ { "wav": tonefile } ] } ) ).to.be.true
    await wait( 500 )
    await closechannel( chan )
    ep.close()

    expect( ep.received() ).to.be.above( 10 )
  } )

  it( "a channel takes audio from an IPv6 far end and answers it there", async function() {
    if( !await hasloopback6() ) this.skip()
    this.timeout( 3000 )
    this.slow( 2000 )

    /* this far end sends: the channel has no remote, and echoes to the
       source its first packet gives it */
    const far = dgram.createSocket( "udp6" )
    let echoed = 0
    far.on( "message", () => echoed++ )
    await new Promise( ( r ) => far.bind( 0, "::1", () => r( undefined ) ) )

    const chan = await prtp.openchannel( { "remote": { "port": 20000, "codec": 0 } } )
    const closed = new Promise( ( r ) => chan.em.once( "close", r ) )
    expect( chan.echo() ).to.be.true
    for( let sn = 0; 50 > sn; sn++ ) {
      far.send( rtppacket( sn ), chan.local.port, "::1" )
      await wait( 20 )
    }
    await wait( 200 )
    chan.close()
    const ev = await closed
    far.close()

    expect( ev.stats.in.count ).to.be.above( 40 )
    expect( echoed ).to.be.above( 30 )
  } )

  it( "a remote with no address still opens a channel", async function() {
    const chan = await prtp.openchannel( { "remote": { "port": 20000, "codec": 0 } } )
    expect( chan.remote( { "port": 20000, "codec": 0 } ) ).to.be.false
    await closechannel( chan )
  } )

  for( const hostname of [ "localhost", "pbx.example.com" ] ) {
    it( `openchannel refuses the hostname ${hostname} with an error`, async function() {
      const ep = await listener()
      const { chan, err } = await tryopen( { "address": hostname, "port": ep.port, "codec": 0 } )
      if( chan ) await closechannel( chan )
      ep.close()

      expect( err, "openchannel resolved: the channel opened with no remote" ).to.be.an( "error" )
      expect( err.message ).to.include( `"${hostname}" is not an IP address` )
      expect( prtp.stats().channel.current ).to.equal( 0 )
    } )
  }

  it( "openchannel refuses an address that is not a string", async function() {
    const { chan, err } = await tryopen( { "address": 2130706433, "port": 20000, "codec": 0 } )
    if( chan ) await closechannel( chan )

    expect( err, "openchannel resolved: the channel opened with no remote" ).to.be.an( "error" )
    expect( err.message ).to.include( "not a string" )
  } )

  it( "remote() refuses a hostname with an error, and the channel keeps its remote", async function() {
    this.timeout( 3000 )
    this.slow( 1500 )

    const a = await listener()
    const b = await listener()
    const chan = await prtp.openchannel( { "remote": { "address": "127.0.0.1", "port": a.port, "codec": 0 } } )
    expect( chan.play( { "loop": true, "files": [ { "wav": tonefile } ] } ) ).to.be.true

    let err
    try {
      chan.remote( { "address": "localhost", "port": b.port, "codec": 0 } )
    } catch( e ) {
      err = e
    }

    await wait( 400 )
    await closechannel( chan )
    a.close()
    b.close()

    expect( err, "remote() did not throw" ).to.be.an( "error" )
    expect( err.message ).to.include( "\"localhost\" is not an IP address" )
    expect( a.received() ).to.be.above( 10 )
    expect( b.received() ).to.equal( 0 )
  } )
} )

describe( "channel remote address through a server", function() {

  /**
   * A mock node that answers open and close, and counts what it is sent.
   */
  function countingnode() {
    const n = new mocknode()
    const seen = { "open": 0, "remote": 0 }
    n.setmessagehandler( "open", ( msg ) => {
      seen.open++
      n.sendmessage( {
        "action": "open",
        "id": msg.id,
        "uuid": "6c1f0f3a-1d0e-4bde-9a0c-2b4f6c0e7a11",
        "local": { "port": 10002, "address": "192.0.2.10" }
      } )
    } )
    n.setmessagehandler( "remote", () => seen.remote++ )
    n.setmessagehandler( "close", ( msg ) => {
      n.sendmessage( { "action": "close", "id": msg.id, "uuid": msg.uuid } )
    } )
    return { n, seen }
  }

  it( "openchannel refuses a hostname before asking a node", async function() {
    const { n, seen } = countingnode()
    const p = await prtp.proxy.listen( undefined, "127.0.0.1", 45611 )
    await n.connect( 45611 )

    let err
    try {
      const chan = await prtp.openchannel( { "remote": { "address": "pbx.example.com", "port": 10000, "codec": 0 } } )
      await chan.close()
    } catch( e ) {
      err = e
    } finally {
      await n.destroy()
      await p.destroy()
    }

    expect( err, "openchannel resolved" ).to.be.an( "error" )
    expect( err.message ).to.include( "\"pbx.example.com\" is not an IP address" )
    expect( seen.open ).to.equal( 0 )
  } )

  it( "remote() refuses a hostname, and sends nothing to the node", async function() {
    const { n, seen } = countingnode()
    const p = await prtp.proxy.listen( undefined, "127.0.0.1", 45612 )
    await n.connect( 45612 )

    let err
    try {
      const chan = await prtp.openchannel()
      try {
        chan.remote( { "address": "localhost", "port": 10000, "codec": 0 } )
      } catch( e ) {
        err = e
      }
      /* an IP address still goes through */
      chan.remote( { "address": "192.0.2.1", "port": 10000, "codec": 0 } )
      await chan.close()
    } finally {
      await n.destroy()
      await p.destroy()
    }

    expect( err, "remote() did not throw" ).to.be.an( "error" )
    expect( err.message ).to.include( "\"localhost\" is not an IP address" )
    expect( seen.open ).to.equal( 1 )
    expect( seen.remote ).to.equal( 1 )
  } )

  it( "a channel opened on the same node refuses a hostname too", async function() {
    const { n, seen } = countingnode()
    const p = await prtp.proxy.listen( undefined, "127.0.0.1", 45613 )
    await n.connect( 45613 )

    let err
    try {
      const chan = await prtp.openchannel()
      try {
        const other = await chan.openchannel( { "remote": { "address": "localhost", "port": 10000, "codec": 0 } } )
        await other.close()
      } catch( e ) {
        err = e
      }
      await chan.close()
    } finally {
      await n.destroy()
      await p.destroy()
    }

    expect( err, "openchannel resolved" ).to.be.an( "error" )
    expect( err.message ).to.include( "\"localhost\" is not an IP address" )
    expect( seen.open ).to.equal( 1 )
  } )
} )

describe( "channel remote address on a node", function() {

  /**
   * Connect a node to a mock server and hand each message the node sends
   * (after its first status) to onmessage, with a way to write back.
   * @param { function } onmessage - ( msg, send ) => void
   */
  async function nodewithmockserver( onmessage ) {
    const mock = new mockserver()
    await mock.listen()
    const state = message.newstate()
    let greeted = false
    mock.onnewconnection( ( sock ) => {
      const send = ( m ) => sock.write( message.createmessage( m ) )
      sock.on( "data", ( data ) => {
        message.parsemessage( state, data, ( msg ) => {
          if( !greeted ) {
            greeted = true
            onmessage( undefined, send )
            return
          }
          onmessage( msg, send )
        } )
      } )
    } )
    const ournode = await prtp.proxy.connect( mock.port )
    return {
      "destroy": async () => {
        ournode.destroy()
        await mock.close()
      }
    }
  }

  it( "an open with a hostname remote fails, and the server is told why", async function() {
    let reply
    const replied = new Promise( ( r ) => reply = r )

    const env = await nodewithmockserver( ( msg, send ) => {
      if( !msg ) {
        send( { "id": "43", "channel": "open", "remote": { "address": "localhost", "port": 10000, "codec": 0 } } )
        return
      }
      if( "open" === msg.action ) {
        /* main: the node opened it; close it again before failing */
        send( { "id": msg.id, "uuid": msg.uuid, "channel": "close" } )
        return
      }
      reply( msg )
    } )

    const msg = await replied
    await env.destroy()

    expect( msg ).to.have.property( "error" ).that.is.a( "string" )
    expect( msg.error ).to.include( "open failed" )
    expect( msg.error ).to.include( "\"localhost\" is not an IP address" )
  } )

  it( "a remote with a hostname is answered with an error, and the channel stays up", async function() {
    this.timeout( 3000 )

    const got = []
    let finished
    const done = new Promise( ( r ) => finished = r )
    let uuid

    const env = await nodewithmockserver( ( msg, send ) => {
      if( !msg ) {
        send( { "id": "43", "channel": "open" } )
        return
      }
      got.push( msg )
      if( "open" === msg.action ) {
        uuid = msg.uuid
        send( { "id": msg.id, "uuid": uuid, "channel": "remote", "remote": { "address": "localhost", "port": 10000, "codec": 0 } } )
        /* main gives no answer: close after a pause either way */
        setTimeout( () => send( { "id": msg.id, "uuid": uuid, "channel": "close" } ), 300 )
        return
      }
      if( "close" === msg.action ) finished()
    } )

    await done
    await env.destroy()

    const errors = got.filter( ( m ) => m.error )
    expect( errors, "no error came back for the remote" ).to.have.lengthOf( 1 )
    expect( errors[ 0 ].error ).to.include( "remote failed" )
    expect( errors[ 0 ].error ).to.include( "\"localhost\" is not an IP address" )
    expect( errors[ 0 ].uuid ).to.equal( uuid )
    expect( got[ got.length - 1 ].action ).to.equal( "close" )
  } )
} )
