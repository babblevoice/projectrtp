/*
Run by projectrtprelay.js under `taskset`, pinned to one CPU, so the
channels' actors compete with this script's own thread: the slow runtime
under which a packet sent straight after `await openchannel()` and `mix()`
used to be dropped, because the receiving leg's remote was only queued, not
applied. Opens one relay pair at a time, sends one packet, and prints
{ rounds, lost } as JSON.

usage: node relayfirstpacket.js <rounds>
*/

const dgram = require( "dgram" )
const projectrtp = require( "../../index" ).projectrtp

const rounds = parseInt( process.argv[ 2 ] || "20" )

/**
 * @returns { Promise< object > } a dgram socket listening on an OS-assigned port
 */
function bindsocket() {
  return new Promise( ( resolve ) => {
    const s = dgram.createSocket( "udp4" )
    s.bind( 0, "127.0.0.1", () => resolve( s ) )
  } )
}

/**
 * @returns { Promise< boolean > } whether bob got the packet alice sent
 */
async function onepair() {
  const alice = await bindsocket()
  const bob = await bindsocket()
  const arrived = new Promise( ( resolve ) => {
    bob.on( "message", ( m ) => { if( 12 < m.length ) resolve( true ) } )
    setTimeout( () => resolve( false ), 1000 )
  } )

  const closed = []
  const mkclose = () => {
    let done
    closed.push( new Promise( ( r ) => { done = r } ) )
    return ( d ) => { if( "close" === d.action ) done() }
  }

  const a = await projectrtp.openchannel(
    { "relay": true, "forcelocal": true, "remote": { "address": "127.0.0.1", "port": alice.address().port, "codec": 96 } },
    mkclose() )
  const b = await projectrtp.openchannel(
    { "relay": true, "forcelocal": true, "remote": { "address": "127.0.0.1", "port": bob.address().port, "codec": 96 } },
    mkclose() )
  a.mix( b )

  const pkt = Buffer.alloc( 12 + 200 )
  pkt[ 0 ] = 0x80
  pkt[ 1 ] = 96
  pkt.writeUInt32BE( 0x11223344, 8 )
  alice.send( pkt, a.local.port, "127.0.0.1" )

  const got = await arrived
  a.close()
  b.close()
  await Promise.all( closed )
  alice.close()
  bob.close()
  return got
}

async function main() {
  projectrtp.run()
  let lost = 0
  for( let i = 0; i < rounds; i++ ) {
    if( !await onepair() ) lost++
  }
  console.log( JSON.stringify( { rounds, lost } ) )
  process.exit( 0 )
}

main()
