/*
  RTP-38: a channel takes media from one source at a time. Two senders to one
  channel's port: only the source is played (echoed) and sent to. Another
  address takes over only once the source has been quiet for 5 s (a NAT
  rebind), or when remote() names it. RTCP on the P+1 port is taken only from
  the source's IP.
*/

const expect = require( "chai" ).expect
const dgram = require( "dgram" )

const projectrtp = require( "../../index" ).projectrtp

/* In the full suite projectrtpserver.js's root before() already calls run();
   it is idempotent, so this only matters when the file runs alone. */
before( () => { projectrtp.run() } )

/* source.rs SOURCE_QUIET */
const quietms = 5000

/**
 * Send one PCMU packet whose payload is all `fill`, so its echo says who sent it.
 * @param { dgram.Socket } sock
 * @param { number } port - the channel's
 * @param { number } sn
 * @param { number } ssrc
 * @param { number } fill
 */
function send( sock, port, sn, ssrc, fill ) {
  const pk = Buffer.alloc( 172, fill )
  pk.writeUInt16BE( 0x8000, 0 )
  pk.writeUInt16BE( sn & 0xffff, 2 )
  pk.writeUInt32BE( ( sn * 160 ) >>> 0, 4 )
  pk.writeUInt32BE( ssrc, 8 )
  sock.send( pk, port, "127.0.0.1" )
}

/**
 * Send `count` packets from `first`, one every 20 ms, starting `delayms` from now.
 * @returns { Promise< number > } the number sent, once all are
 */
function stream( sock, port, ssrc, fill, count, delayms = 0 ) {
  return new Promise( ( resolve ) => {
    setTimeout( () => {
      let sn = 0
      const timer = setInterval( () => {
        send( sock, port, sn, ssrc, fill )
        sn++
        if( sn >= count ) {
          clearInterval( timer )
          resolve( count )
        }
      }, 20 )
    }, delayms )
  } )
}

/**
 * A receiver report about `aboutssrc` (as projectrtprtcp.js builds one).
 * @param { number } senderssrc
 * @param { number } aboutssrc
 * @param { number } fraction
 * @param { number } cumulative
 * @returns { Buffer }
 */
function buildrr( senderssrc, aboutssrc, fraction, cumulative ) {
  const b = Buffer.alloc( 32 )
  b[ 0 ] = 0x80 | 0x01 /* V=2, RC=1 */
  b[ 1 ] = 201
  b.writeUInt16BE( 7, 2 ) /* (32 bytes / 4) - 1 */
  b.writeUInt32BE( senderssrc >>> 0, 4 )
  b.writeUInt32BE( aboutssrc >>> 0, 8 )
  b[ 12 ] = fraction
  b[ 13 ] = ( cumulative >> 16 ) & 0xff
  b[ 14 ] = ( cumulative >> 8 ) & 0xff
  b[ 15 ] = cumulative & 0xff
  /* ext highest seq, jitter, LSR and DLSR are 0 */
  return b
}

/**
 * A socket recording the payload byte and arrival time of everything sent to it.
 * @returns { Promise< { sock: dgram.Socket, port: number, got: Array< { fill: number, at: number } > } > }
 */
async function peer() {
  const sock = dgram.createSocket( "udp4" )
  const got = []
  sock.on( "message", ( m ) => got.push( { fill: m[ 12 ], at: Date.now() } ) )
  await new Promise( ( r ) => sock.bind( 0, "127.0.0.1", r ) )
  return { sock, port: sock.address().port, got }
}

describe( "rtpchannel source", function() {

  it( "plays and sends to only its source, and follows a rebind once the source is quiet", async function() {
    this.timeout( 20000 )
    this.slow( 10000 )

    const far = await peer()
    const other = await peer()
    let closed
    const close = new Promise( ( r ) => closed = r )

    /* The SDP address is not where the far end sends from (a NAT) */
    const channel = await projectrtp.openchannel(
      { "remote": { "address": "127.0.0.1", "port": 20766, "codec": 0 } },
      ( d ) => { if( "close" === d.action ) closed( d ) } )
    expect( channel.echo() ).to.be.true

    /* far: 1 s of audio, then nothing. other: from 100 ms on, for 7 s */
    const started = Date.now()
    const farsent = stream( far.sock, channel.local.port, 0x1111, 0xaa, 50 )
    const othersent = stream( other.sock, channel.local.port, 0x2222, 0xbb, 350, 100 )
    const sent = ( await farsent ) + ( await othersent )
    await new Promise( ( r ) => setTimeout( r, 300 ) )
    channel.close()
    const d = await close

    far.sock.close()
    other.sock.close()

    /* far got its own audio back, and nothing else */
    expect( far.got.length ).to.be.within( 30, 50 )
    expect( far.got.every( ( p ) => 0xaa === p.fill ) ).to.be.true

    /* other got nothing while far was live, then its own audio */
    expect( other.got.length ).to.be.above( 20 )
    expect( other.got.every( ( p ) => 0xbb === p.fill ) ).to.be.true
    const farlast = far.got[ far.got.length - 1 ].at
    expect( other.got[ 0 ].at - farlast ).to.be.at.least( quietms - 500 )
    expect( other.got[ 0 ].at - started ).to.be.at.least( 1000 + quietms - 500 )

    /* every datagram was either taken or refused */
    expect( d.stats.in.count + d.stats.in.foreign ).to.equal( sent )
    expect( d.stats.in.foreign ).to.be.at.least( 200 )
    expect( d.stats.in.source ).to.deep.equal( { "address": "127.0.0.1", "port": other.port } )
    expect( d.stats.in.sourcechanges ).to.equal( 1 )
  } )

  it( "moves to the address remote() gives at once", async function() {
    this.timeout( 10000 )
    this.slow( 5000 )

    const a = await peer()
    const b = await peer()
    let closed
    const close = new Promise( ( r ) => closed = r )

    const channel = await projectrtp.openchannel(
      { "remote": { "address": "127.0.0.1", "port": a.port, "codec": 0 } },
      ( d ) => { if( "close" === d.action ) closed( d ) } )
    expect( channel.echo() ).to.be.true

    /* Both send for 3 s, the same stream from two addresses */
    const asent = stream( a.sock, channel.local.port, 0x1111, 0xaa, 150 )
    const bsent = stream( b.sock, channel.local.port, 0x1111, 0xbb, 150, 10 )

    await new Promise( ( r ) => setTimeout( r, 1000 ) )
    expect( b.got.length ).to.equal( 0 )
    expect( a.got.length ).to.be.above( 20 )
    /* A re-INVITE moved the call to b */
    expect( channel.remote( { "address": "127.0.0.1", "port": b.port, "codec": 0 } ) ).to.be.true
    const moved = Date.now()

    const sent = ( await asent ) + ( await bsent )
    await new Promise( ( r ) => setTimeout( r, 300 ) )
    channel.close()
    const d = await close

    a.sock.close()
    b.sock.close()

    expect( a.got.every( ( p ) => 0xaa === p.fill ) ).to.be.true
    expect( a.got.filter( ( p ) => p.at > moved + 300 ).length ).to.equal( 0 )
    /* b gets what was still in the jitter buffer, then its own audio */
    expect( b.got.filter( ( p ) => 0xbb === p.fill ).length ).to.be.above( 40 )
    expect( b.got[ b.got.length - 1 ].fill ).to.equal( 0xbb )

    expect( d.stats.in.count + d.stats.in.foreign ).to.equal( sent )
    expect( d.stats.in.source ).to.deep.equal( { "address": "127.0.0.1", "port": b.port } )
    expect( d.stats.in.sourcechanges ).to.equal( 1 )
  } )

  it( "takes RTCP on its P+1 port only from the source's IP", async function() {
    this.timeout( 5000 )
    this.slow( 2000 )

    const far = await peer()
    /* The far end's RTCP comes from a port of its own, not its RTP port + 1,
       as it does behind a NAT */
    const farrtcp = await peer()
    const stranger = dgram.createSocket( "udp4" )
    await new Promise( ( r ) => stranger.bind( 0, "127.0.0.2", r ) )
    let closed
    const close = new Promise( ( r ) => closed = r )

    const channel = await projectrtp.openchannel(
      { "remote": { "address": "127.0.0.1", "port": far.port, "codec": 0 } },
      ( d ) => { if( "close" === d.action ) closed( d ) } )

    await stream( far.sock, channel.local.port, 0x1111, 0xaa, 10 )
    farrtcp.sock.send( buildrr( 0x1111, channel.local.ssrc, 25, 12 ),
      channel.local.port + 1, "127.0.0.1" )
    await new Promise( ( r ) => setTimeout( r, 50 ) )
    stranger.send( buildrr( 0x2222, channel.local.ssrc, 99, 999 ),
      channel.local.port + 1, "127.0.0.1" )
    await new Promise( ( r ) => setTimeout( r, 200 ) )
    channel.close()
    const d = await close

    far.sock.close()
    farrtcp.sock.close()
    stranger.close()

    /* The far end's report, not the stranger's */
    expect( d.stats.rtcp.out.fractionlost ).to.equal( 25 )
    expect( d.stats.rtcp.out.cumulativelost ).to.equal( 12 )
    expect( d.stats.in.rtcpforeign ).to.equal( 1 )
    expect( d.stats.in.foreign ).to.equal( 0 )
  } )
} )
