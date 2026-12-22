

const net = require( "net" )
const { v4: uuidv4 } = require( "uuid" )

const EventEmitter = require( "events" )
const message = require( "./message" )

const opentimeout = 5000

/* Keepalive probes on a connection to a node after this long idle. A call's
   connection can sit idle for its whole length, and a load balancer between
   us may forget an idle connection: Docker swarm's VIP (IPVS) does after 900 s
   by default. Without a probe neither end hears it has gone until it next
   writes, and a node closes the channels of a connection it loses (RTP-36). */
const keepalivedelay = 60 * 1000

/**
 * Node host address and port object
 * @typedef { object } nodehost
 * @property { number } port
 * @property { string } host
 * @property { string } [ instance ]
 */

const nodeconnectiontype = { "listen": 1, "connect": 2 }

/**
 * When we connect to a node track the connection with this object
 * @typedef { object } nodeconnection
 * @property { net.Socket } sock
 * @property { string } instance - the instance id - reported by the node (we provide default until we have the node id)
 * @property { boolean } rejectconnections - no longer accept new channel requests
 * @property { object } status - the most recent status message
 * @property { number } type - nodeconnectiontype
 */


/**
 * @typedef { object } channelbridge
 * @property { channel } left
 * @property { channel } right
 * @property { Set< channel > } channels
 */
/**
 * @typedef { object } nodebridge
 * @property { Array< channelbridge > } bridges
 * @property { string } main
 */

/**
 * The remote (listening) nodes
 * @type { Array< nodehost > }
 */
let listeningnodes = []

/**
 * Our nodes which have connected to our listening server.
 * @type { Map< string, nodeconnection > }
 */
let nodes = new Map()

/**
 * @type { Map< string, channel > }
 * @ignore
 */
const channels = new Map() /* track where our channels are */

/**
 * TODO
 * Make it pick based more on suitable data such as workercount of node or number of used channels etc.
 * @param { undefined|string } instance - opt for this instance if it exists
 * @returns { nodeconnection }
 * @ignore
 */
function randomenode( instance ) {

  if( instance && nodes.has( instance ) )
    return nodes.get( instance )

  let index = between( 0, nodes.size )
  for( const node of nodes.keys() ) {
    if( 0 === index ) {
      return nodes.get( node )
    }
    index--
  }
}

/**
 * @returns { nodehost }
 * @ignore
 */
function randomconnectnode() {
  return listeningnodes[ between( 0, listeningnodes.length ) ]
}

/**
* @ignore
*/
class channel {

  /** @type { string } */
  id

  /** 
   * @private
   * @type { function } 
   */
  openresolve

  /**
   * listening or connection
   * @private
   * @type { "l" | "c" }
   */
  ctype

  /** 
   * @private
   * @type { function } 
   */
  closeresolve

  /** 
   * @private
   * @type { function } 
   */
  openreject

  /** 
   * @private
   * @type { function } 
   */
  closereject

  /** 
   * @private
   * @type { NodeJS.Timeout }
   */
  opentimer

  /** 
   * @private
   * @type { NodeJS.Timeout }
   */
  closetimer

  /** 
   * Array of messages sent to and from the remote end.
   * @type { Array< any > } 
   */
  history

  /** 
   * @private
   * @type { object } 
   */
  em

  /**
   * @private
   * @type { boolean }
   */
  _sockerr

  /**
   * @type { nodeconnection }
   */
  connection

  /**
   * Reported from our open channel request and provides port information
   * @type { object }
   */
  channel

  /**
   * Keep track of channels created by one single outbound connection.
   * @type { Array< channel > }
   */
  channels

  /**
   * @private
   * @type { nodebridge }
   */
  _bridge

  #connected = false

  /* The open was given up on (it timed out, or the channel was closed first)
     while the node may still open the channel. Nobody holds this channel, so
     it passes no events on, and if the node's open arrives late _runopen
     closes the channel on the node again (RTP-36). */
  #abandoned = false

  /* what close() returns while its close is on its way */
  #closepromise

  /* livestats() requests awaiting a reply: reqid -> resolve, in request order */
  #livestatspending = new Map()
  #livestatsreqid = 0

  /**
   * 
   */
  constructor( id ) {

    if( id ) this.id = id
    else this.id = uuidv4()
    channels.set( this.id, this )

    this.history = []
    /**
     * @member { object }
     * @summary other method for caller to use to receive events from our channel
     */
    this.em = new EventEmitter()

    this._sockerr = false
  }

  /**
 * @typedef { function } channelcallback
 * @param { array } msg - parsed js object
 * @returns { void }
 */

  /**
   * Creates a new channel based on a request to open a channel on a remote
   * node which is already connected to us via the listen mechanism.
   * @param { object } request
   * @param { object } remotenode
   * @param { channelcallback } cb
   * @param { function } openresolve
   * @param { function } openreject
   * @returns { channel }
   * @internal
   */
  static _createforlisten( request, remotenode, cb, openresolve, openreject ) {

    const newchannel = new channel( request.id )
    newchannel.ctype = "l"

    newchannel.connection = remotenode
    if( cb ) newchannel.em.on( "all", cb )

    newchannel.openresolve = openresolve
    newchannel.openreject = openreject

    newchannel._write( request )

    channels.set( newchannel.id, newchannel )

    newchannel.channels = [ newchannel ]

    return newchannel
  }

  /**
   * Connects to a RTP server then creates channel
   * @param { object } options
   * @param { channelcallback } cb
   * @param { function } openresolve
   * @param { function } openreject
   * @returns { Promise< channel > } - resolves when the connection is connected
   * @internal
   */
  static _createforconnect( options, cb, openresolve, openreject ) {

    const newchannel = new channel( options.id )

    newchannel.ctype = "c"

    if( cb ) newchannel.em.on( "all", cb )
    const connecttonode = randomconnectnode()
    return new Promise( connectresolve => {

      newchannel.connection = {
        sock: net.createConnection( connecttonode.port, connecttonode.host ),
        "instance": connecttonode.instance,
        "rejectconnections": false,
        "status": {},
        "type": nodeconnectiontype.connect
      }

      newchannel.openresolve = openresolve
      newchannel.openreject = openreject

      newchannel.connection.sock.setKeepAlive( true, keepalivedelay )
      newchannel.channels = [ newchannel ]

      newchannel.connection.sock.on( "connect", () => {
        newchannel._write( options )
        newchannel.#connected = true
        if ( connectresolve ) connectresolve( newchannel )
      } )

      newchannel.opentimer = setTimeout( () => {
        if( newchannel.openreject ) {
          let addmesg = ""
          if( newchannel.#connected ) addmesg = " - post connect"
          newchannel.openreject( new Error( "timed out waiting for open" + addmesg ) )
          delete newchannel.openresolve
          delete newchannel.openreject
          delete newchannel.opentimer
          newchannel.#abandoned = true
        }
      }, opentimeout )

      const state = message.newstate()
      newchannel.connection.sock.on( "data", ( data ) => {
        message.parsemessage( state, data, ( /** @type { object } */ receivedmsg ) => {

          for ( const chnl of newchannel.channels ) {
            if ( receivedmsg.id === chnl.id ) chnl._on( receivedmsg )
          }

          /* correct the instance id - i.e. in a proxy enviroment (docker swarm) instance may differ */
          if( receivedmsg && receivedmsg.status && receivedmsg.status.instance ) {
            newchannel.connection.instance = receivedmsg.status.instance
          }
        } )
      } )

      newchannel.connection.sock.on( "error", ( e ) => {
        newchannel._sockerr = true
        console.error( e )
      } )

      /* We made this connection and nothing makes it again, so its channels
         end with it. A copy: each channel leaves the list as it ends. */
      newchannel.connection.sock.on( "close", () => {
        for( const chnl of [ ...newchannel.channels ] ) chnl._nodelost()
      } )
    } )
  }

  /**
   * This method forces an open channel on the same remote node.
   * @param { object } options
   * @param { channelcallback } cb
   * @returns { Promise< channel > }
   */
  openchannel( options = undefined, cb = undefined ) {
    if( "function" == typeof options ) {
      cb = options
      options = {}
    } else if ( !options ) options = {}

    options.channel = "open"

    const resolvepromise = new Promise( ( resolve, reject ) => {

      if( !this.connection ) {
        reject( new Error( "No connection" ) )
        return
      }

      const newchannel = new channel()
      if( cb ) newchannel.em.on( "all", cb )

      newchannel.ctype = this.ctype
      newchannel.connection = this.connection
      newchannel.channels = this.channels
      newchannel.channels.push( newchannel )
      newchannel.openresolve = resolve
      newchannel.openreject = reject
      newchannel._write( options )

      newchannel.opentimer = setTimeout( () => {
        if( newchannel.openreject ) {
          newchannel.openreject( new Error( "timed out waiting for open" ) )
          delete newchannel.openresolve
          delete newchannel.openreject
          delete newchannel.opentimer
          newchannel.#abandoned = true
        }
      }, opentimeout )
    } )

    return resolvepromise
  }

  /**
   * @summary Sets or changes the remote of the RTP stream. This can also
   * be passed into the channel.create() object.
   * @param {Object} remote - see channel.create
   * @returns { void }
   */
  remote( remote ) {
    this._write( {
      "channel": "remote",
      "remote": remote
    } )
  }

  /**
   * Closes the channel. Resolves with the node's close message, which also
   * reaches the channel's callback. Rejects, with no close event, when the
   * node answers with an error (it doesn't know the channel), when the
   * connection to the node closes first, or when the channel is not closed
   * within the timeout (5 seconds unless options.timeout says otherwise).
   * @param { object } [ options ]
   * @param { number } [ options.timeout ] - different timeout to wait
   * @returns { Promise< object > }
   */
  close( options ) {

    /* A close is already on its way: its answer settles this call too, where
       a second request would leave the first call's promise never settled. */
    if( this.closeresolve ) return this.#closepromise

    let timeout = opentimeout
    if( options && options.timeout ) timeout = options.timeout

    this.#closepromise = new Promise( ( resolve, reject ) => {
      this.closeresolve = resolve
      this.closereject = reject
    } )

    if( this.openreject ) {
      this.openreject( new Error( "Channel closed before open" ) )
      clearTimeout( this.opentimer )
      delete this.openresolve
      delete this.openreject
      delete this.opentimer
      this.#abandoned = true
    }

    /* The connection has gone, so the close can't reach the node and nothing
       can answer it (RTP-36). A node that connected to us may still connect
       again: until its channel is ended, the close waits, and goes again on
       the new connection (_nodeback). */
    const gone = this.connection && this.connection.sock && this.connection.sock.destroyed
    if( gone && ( "l" !== this.ctype || this !== channels.get( this.id ) ) ) {
      this.#rejectclose( new Error( "Connection closed" ) )
      return this.#closepromise
    }

    this.closetimer = setTimeout( () => {
      this.#rejectclose( new Error( "timed out waiting for close" ) )
    }, timeout )

    /* close us */
    this._write( {
      "channel": "close",
      "uuid": this.uuid
    } )

    return this.#closepromise
  }

  /**
   * Reject a close() still waiting for its answer.
   * @param { Error } err
   * @returns { void }
   */
  #rejectclose( err ) {
    if( !this.closereject ) return
    this.closereject( err )
    clearTimeout( this.closetimer )
    delete this.closeresolve
    delete this.closereject
    delete this.closetimer
  }

  /**
   * The connection to the node has dropped, so the answer to a pending open
   * may never come: reject the open, and give it up, so the channel is closed
   * again if the node opens it after all (RTP-36).
   * @returns { void }
   * @ignore
   */
  _nodedropped() {
    if( !this.openreject ) return
    this.openreject( new Error( "Connection closed whilst waiting for open" ) )
    clearTimeout( this.opentimer )
    delete this.openresolve
    delete this.openreject
    delete this.opentimer
    this.#abandoned = true
  }

  /**
   * The connection to the node has gone for good: nothing more comes from
   * the node for this channel, and the node closes the channels of a
   * connection it loses (RTP-36). A channel the caller holds gets a close
   * event, with reason "connection lost", as if the node had closed it, so
   * its call ends; a pending close resolves with it. Any other channel is
   * forgotten, its pending open or close rejected.
   * @returns { void }
   * @ignore
   */
  _nodelost() {
    this._nodedropped()

    if( this.uuid && !this.#abandoned ) {
      this._on( {
        "id": this.id,
        "uuid": this.uuid,
        "action": "close",
        "reason": "connection lost"
      } )
      return
    }

    this.#rejectclose( new Error( "Connection closed whilst waiting for close" ) )
    this.#cleanupsharedchannels()
    channels.delete( this.id )
  }

  /**
   * The node connected to us again (listen mode), on connection: carry on
   * over it. A close sent while it was away may never have reached it, so it
   * goes again; the node answers it either way.
   * @param { nodeconnection } connection
   * @returns { void }
   * @ignore
   */
  _nodeback( connection ) {
    this.connection = connection
    if( this.closeresolve ) this._write( { "channel": "close" } )
  }

  /**
   * @summary Adds another channel to mix with this one
   * @param {channel} other
   * @returns { Promise< Boolean > }
   */
  async mix( other ) {
    if( !other ) return false
    if( !other.uuid ) return false

    this._write( {
      "channel": "mix",
      "other": {
        "id": other.id,
        "uuid": other.uuid
      }
    } )

    return true
  }

  /**
   * @summary Live media-flow counters for this channel, fetched from the node
   * that hosts it: { relay, in: { count, accepted, rtcp, decryptfailed, prekey,
   * ratedropped, framedropped, oversizedropped, nackdropped }, out: { count, dropped, ptdropped },
   * relaylimits: { bitrate, burst, packetrate, framerate, maxfs },
   * streams: [ { source, ssrc, sourcessrc, pt } ] }.
   * The "registered but no media flowing" detector for relay (video) legs -
   * poll it and watch in.accepted + in.rtcp. `streams` is a relay leg's
   * outbound stream mapping (see the channel typedef in index.js). A local
   * channel returns the same object synchronously, so always await it.
   * Polling traffic is kept out of the channel history and the "all" callback.
   * @param { number } [ timeout ] - mS to wait for the node's reply
   * @returns { Promise< object > }
   */
  livestats( timeout = 2000 ) {
    return new Promise( ( resolve, reject ) => {
      /* each request carries its own id, echoed in the reply, so concurrent
         callers each get their own answer (and a late reply to a request
         that timed out is not handed to the next caller) */
      const reqid = ++this.#livestatsreqid
      const timer = setTimeout( () => {
        this.#livestatspending.delete( reqid )
        reject( new Error( "timed out waiting for livestats" ) )
      }, timeout )
      this.#livestatspending.set( reqid, ( stats ) => {
        clearTimeout( timer )
        resolve( stats )
      } )
      this._write( { "channel": "livestats", reqid }, false )
    } )
  }

  /**
   * Resolve the livestats() request a reply answers: by its echoed reqid,
   * or - from a node that predates reqid - the oldest outstanding one, as
   * replies arrive in request order over the one node connection.
   * @param { object } msg
   */
  #onlivestats( msg ) {
    let reqid = msg.reqid
    if( undefined === reqid ) reqid = this.#livestatspending.keys().next().value
    const done = this.#livestatspending.get( reqid )
    if( !done ) return
    this.#livestatspending.delete( reqid )
    done( msg.livestats )
  }

  /**
  @summary Removes us from an existing mix
  @returns { boolean }
  */
  unmix() {
    //this._removebridge()
    this._write( {
      "channel": "unmix",
    } )
    
    return true
  }

  /**
  @summary Send RFC 2833 DTMF digits i.e. channel.dtmf( "#123*" )
  @param { string } digits
  @returns { boolean }
  */
  dtmf( digits ) {
    this._write( {
      "channel": "dtmf",
      "digits": digits
    } )
    return true
  }

  /**
  @summary Echos receved RTP back out when unmixed
  @returns { boolean }
  */
  echo() {
    this._write( {
      "channel": "echo"
    } )
    return true
  }

  /**
   * @summary individual soundsoup file
   * @typedef { Object } soundsoupfile
   * @property { ( number | boolean ) } [ soundsoupfile.loop ] - continue looping this soup file until other instruction (or the number of loops)
   * @property { String } soundsoupfile.wav - the filename of the soundsoup file
   * @property { number } [ soundsoupfile.start ] - mS into the file where to start playing
   * @property { number } [ soundsoupfile.stop ] - mS into the file where to stop playing
   */

  /**
   * @typedef { Object } soundsoup
   * @property { ( number | boolean ) } [ soundsoup.loop ] continue looping this soup until other instruction (or the number of loops)
   * @param { boolean } [ soundsoup.interupt ] does a telephone-event interupt (end) the playback
   * @param { Array.< soundsoupfile > } soundsoup.files
   */

  /**
   * @summary Plays audio to the channel when unmixed
   * @param { soundsoup } soundsoup
   */
  play( soundsoup ){
    this._write( {
      "channel": "play",
      "soup": soundsoup
    } )
    return true
  }

  /**
  @summary Plays audio to the channel when unmixed
  @param { Object } options
  @param { string } options.file - filename of the recording
  @param { string } [ options.direction="both" ] - which side(s) of the call to record: "in" (only what the
    remote party sends us — use for STT captures so our own playback never lands in the file), "out" (only
    what we send: player/echo, or the far leg in a mix), "both" (default - mono sums both legs, stereo
    interleaves L=in R=out)
  @param { number } [ options.startabovepower ] - only start the recording if the average power goes above this value
  @param { number } [ options.finishbelowpower ] - finish the recording if the average power drops below this level
  @param { number } [ options.minduration ] - ensure we have this many mS recording
  @param { number } [ options.maxduration ] - regardless of power options finish when this mS long
  @param { number } [ options.poweraveragepackets ] - number of packets to average the power calcs over
  @param { boolean } [ options.pause ] - pause the recording this function can be called again to pause and resume the recording
  @param { boolean } [ options.finish=false ] - finish the recording
  @returns { boolean }
  */
  record( options ) {
    this._write( {
      "channel": "record",
      "options": options
    } )
    return true
  }

  /**
  @summary Combined play then record - starts playback then immediately activates recording when play ends (zero-gap).
  Optionally supports barge-in where incoming speech interrupts playback and starts recording with pre-buffered audio.
  @param { Object } options
  @param { soundsoup } options.soup - sound soup definition for playback
  @param { Object } options.record - record options (same as record() options)
  @param { boolean } [ options.interrupt=false ] - enable barge-in via power detection
  @param { number } [ options.bargeinpower ] - power threshold for barge-in
  @param { number } [ options.bargeinpoweraveragepackets=5 ] - power averaging window for barge-in
  @param { boolean } [ options.concurrent=false ] - concurrent-capture mode: the recorder opens immediately and
    records the caller's answer *while the prompt keeps playing* (gated by startabovepower until they speak); the
    prompt is NOT interrupted by inbound energy. Call stopplay() to end the prompt once the answer is acceptable.
    Mutually exclusive with interrupt.
  @returns { boolean }
  */
  playrecord( options ) {
    this._write( {
      "channel": "playrecord",
      "options": options
    } )
    return true
  }

  /**
  @summary Stop the currently-playing prompt immediately, leaving any running recorder untouched.
  Companion to playrecord({ concurrent: true }): capture the answer while the prompt plays, then call this
  to "fire" the interrupt once the answer is acceptable.
  @returns { boolean }
  */
  stopplay() {
    this._write( {
      "channel": "stopplay"
    } )
    return true
  }

  /**
  @summary Freeze the currently-playing prompt in place (position, loop counters) without destroying it -
  the channel sends silence until resumeplay(). Emits play/"paused". Recorders are untouched. Use it to
  pause the prompt the moment the caller speaks, then resume (not restart) if the capture turns out not
  to be an answer (e.g. a cough).
  @returns { boolean }
  */
  pauseplay() {
    this._write( {
      "channel": "pauseplay"
    } )
    return true
  }

  /**
  @summary Resume a prompt frozen by pauseplay() from where it left off - resume, not restart.
  Emits play/"resumed".
  @returns { boolean }
  */
  resumeplay() {
    this._write( {
      "channel": "resumeplay"
    } )
    return true
  }

  /**
  @summary Enable/disable the sending and receiving of RTP traffic
  @param { Object } options
  @param { boolean } [ options.send ]
  @param { boolean } [ options.recv ]
  @returns { boolean }
  */
  direction( options ) {
    this._write( {
      "channel": "direction",
      options
    } )
    return true
  }

  /**
  @summary Start live transcription on the channel. The command itself is a no-op
  at the channel level - it is consumed by the node's pre hook, which binds the
  token to this channel and taps its audio (getchannel() + createReadStream) to
  stream speech-to-text.
  @param { Object } options
  @param { string } options.token - identifier the audio-tap consumer binds to
  @param { string } [ options.engine ] - STT engine
  @param { string } [ options.language ] - BCP-47 hint
  @param { string } [ options.model ] - engine model override
  @returns { boolean }
  */
  transcribe( options ) {
    this._write( {
      "channel": "transcribe",
      options
    } )
    return true
  }

  /**
   * We have received the open confirm message so we should action it
   * @private
   * @param { object } msg
   * @returns { boolean } - is further processing required
   */
  _runopen( msg ) {
    if( "open" !== msg.action ) return false

    this.local = msg.local
    this.action = msg.action
    this.uuid = msg.uuid

    /* The node opened the channel after we gave up on its open, so nobody
       holds it: close it again by the uuid it has just told us, or it holds
       a port on the node until its idle timeout ends it (RTP-36). */
    if( this.#abandoned ) {
      this._write( { "channel": "close" } )
      return true
    }

    if( !this.openresolve ) return true
    this.openresolve( this )
    clearTimeout( this.opentimer )
    delete this.openresolve
    delete this.openreject
    delete this.opentimer

    return true
  }

  /**
   * We have received a close message so we should action it
   * @param { object } msg
   * @returns { void }
   * @private
   */
  _runclose( msg ) {
    if( this.openreject ) {
      console.error( "Received close before open", msg )
      this.openreject( new Error( "Received close before open" ) )
      clearTimeout( this.opentimer )
      delete this.openresolve
      delete this.openreject
      delete this.opentimer
    }

    if( this.closeresolve ) {
      this.closeresolve( msg )
      clearTimeout( this.closetimer )
      delete this.closeresolve
      delete this.closereject
      delete this.closetimer
    }

    this.#cleanupsharedchannels()
    channels.delete( this.id )
  }

  #cleanupsharedchannels() {
    if( !this.channels ) return

    // adjust with filter
    const index = this.channels.indexOf( this )
    if( -1 < index ) this.channels.splice( index, 1 )

    if( "c" !== this.ctype ) return
    if( 0 !== this.channels.length ) return
    if( !this.connection.sock ) return

    this.connection.sock.destroy()
  }

  #haserror( msg ) {
    if( !msg.error ) return false
    console.error( msg )

    /* The node's answer to a close it could not act on (RTP-36). It settles
       the close as the close's timeout would have, only without the wait: the
       channel is left where it is, so anything the node still sends for it
       arrives as it did before. */
    if( "close" === msg.action ) {
      this.#rejectclose( new Error( msg.error ) )
      return true
    }

    /* Any other error before the open was answered, or after it was given up
       on, is the node failing to open the channel: it holds nothing for it. */
    const openfailed = !!this.openreject || ( this.#abandoned && !this.uuid )

    if( this.openreject ) {
      this.openreject( new Error( msg.error ) )
      clearTimeout( this.opentimer )
      delete this.openresolve
      delete this.openreject
      delete this.opentimer
    }

    if( openfailed ) {
      this.#cleanupsharedchannels()
      channels.delete( this.id )
    }

    return true
  }

  /**
   * Called by our socket to pass data back up the chain.
   * @ignore
   * @param { object } msg 
   */
  _on( msg ) {
    msg.now = new Date()
    msg.timestamp = msg.now.getTime()
    /* a reply to livestats() - not a channel event, so it neither lands in
       the history nor reaches the "all" callback */
    if( "livestats" === msg.action ) {
      this.#onlivestats( msg )
      return
    }
    this.history.push( msg )
    if( this._runopen( msg ) ) return
    if( this.#haserror( msg ) ) return

    /* The caller was told the open failed, so it holds no channel to hear
       from: a close here would be counted against channels it does hold. */
    if( !this.#abandoned ) {
      this.em.emit( "all", msg )
      this.em.emit( msg.action, msg )
    }

    if( "close" == msg.action ) this._runclose( msg )
  }

  /**
   * Pass a message to the node.
   * @private
   * @param { object } msg 
   * @param { boolean } [ record ] - add to the channel history
   * @returns { boolean }
   */
  _write( msg, record = true ) {
    msg.id = this.id
    const uuid = this.uuid
    if( "" !== uuid ) {
      msg.uuid = uuid
    }

    this.connection.sock.write( message.createmessage( msg ) )
    
    msg.now = new Date()
    msg.timestamp = msg.now.getTime()
    if( record ) this.history.push( msg )

    if( this._sockerr && nodeconnectiontype.connect == this.connection.type ) {
      nodes.delete( this.connection.instance )
      try { this.connection.sock.destroy() } catch ( e ) { console.trace( "Unhandled error" )}
      return false
    }

    return true
  }
}

/**
 * @param { number } min
 * @param { number } max
 * @returns { number }
 */
function between( min, max ) {
  return Math.floor(
    Math.random() * ( max - min ) + min
  )
}

/**
 * @ignore
 */
class rtpserver {

  /**
   * @summary An RTP server. A proxy to remote RTP servers - we can connect (connect) to them
   * or they can connect to us (listen)
   * @hideconstructor
   */

  /**
   * @private
   * @type { function }
   */
  _closingpromiseresolve

  /**
   * @private
   * @type { function }
   */
  _onnewconnectionpromise

  /**
   * How long, in mS, a node whose connection to us drops has to connect again
   * before its channels are ended with a "connection lost" close (RTP-36). A
   * node that connects to us reconnects by itself, within a few seconds, and
   * its channels carry on over the new connection.
   * @type { number }
   */
  reconnectgrace = 10000

  /* nodes whose connection dropped, until they connect again or
     reconnectgrace passes: nodeconnection -> timer */
  #lostnodes = new Map()

  #destroying = false

  /**
   * 
   * @param { number } port 
   * @param { string } address 
   * @param { object } em 
   */
  constructor( port = -1, address = "", em = undefined ) {
    this.port = port
    this.address = address
    if( em ) this.em = em
  }

  /**
  @summary Listen for new connections.
  @returns { Promise< void > }
  */
  async listen() {

    let listenpromiseresolve
    const listenpromise = new Promise( ( r ) => listenpromiseresolve = r )

    this.server = net.createServer( this._onnewconnection.bind( this ) )

    this.server.on( "error", ( e ) => {
      // It DOES exist
      // @ts-ignore
      if ( "EADDRINUSE" === e.code ) {
        console.log( "Address in use, retrying..." )
        this.server.close()
        setTimeout(() => {
          this.server.listen( this.port, this.address )
        }, 1000 )
      }
    } )

    this.server.listen( this.port, this.address )
    this.server.on( "listening", () => listenpromiseresolve( this ) )
    this.server.on( "close", this._oncloseconnection.bind( this ) )

    await listenpromise
  }

  /**
   * Hidden function which is called by our main project RTP when we have servers connected.
   * @param { object } options
   * @param { channelcallback } callback
   * @returns { Promise< channel > }
   * @internal
   */
  openchannel( options, callback = undefined ) {

    return new Promise( ( resolve, reject ) => {

      if( 0 === nodes.size && 0 === listeningnodes.length ) {
        console.error( "No available RTP nodes" )
        reject( new Error( "No available RTP nodes" ) )
      }

      const request = JSON.parse( JSON.stringify( options ) )
      request.channel = "open"
  
      const node = randomenode( options.nodeinstance )

      if ( 0 < nodes.size ) channel._createforlisten( request, node, callback, resolve, reject )
      else channel._createforconnect( request, callback, resolve, reject )

    } )
  }

  /**
   * 
   * @param { string } node 
   */
  closenode( node ) {
    const current_node = nodes.get( node )
    if ( !current_node.rejectconnections ) current_node.rejectconnections = true
    if ( 0 === current_node.status.channel.current) {
      current_node.sock.destroy()
      nodes.delete( node )
    }
  }
  /**
   * @summary Close and clean up
   */
  destroy() {

    serverinterface._clear()

    this.#destroying = true
    for( const timer of this.#lostnodes.values() ) clearTimeout( timer )
    this.#lostnodes.clear()

    return new Promise( resolve => {
      this._closingpromiseresolve = resolve
      for ( const [ , node ] of nodes.entries() ) {
        if( node.sock ) node.sock.destroy()
      }

      this.server.close( () => {
        this.server.unref()
        if( this._closingpromiseresolve ) this._closingpromiseresolve()
        delete this._closingpromiseresolve
      } )

      if( this._onnewconnectionpromise ) {
        this._onnewconnectionpromise()
        delete this._onnewconnectionpromise
      }

      nodes = new Map()
    } )
  }

  /**
   * @summary Return a promise which reslolves on the next new connection.
   * Used for testing purposes only - not expected to be used in production.
   * @returns { Promise< void > }
   */
  waitfornewconnection() {
    return new Promise( resolve => {
      if( 0 < nodes.size ) {
        resolve()
        return
      }
      this._onnewconnectionpromise = resolve
    } )
  }

  /**
   * Clean up after we stop lisening
   * @returns { void }
   */
  _oncloseconnection() {
    if( this._closingpromiseresolve ) this._closingpromiseresolve()
    delete this._closingpromiseresolve
  }

  /**
   * A node's connection to us has dropped. Its pending opens are given up
   * now, as their answers may never come. It has reconnectgrace to connect
   * again (#nodeback); after that its channels are ended, as nothing can
   * reach them (RTP-36).
   * @param { nodeconnection } lost
   * @returns { void }
   */
  #nodelost( lost ) {
    if( this.#destroying ) return

    let held = false
    for( const chan of channels.values() ) {
      if( chan.connection !== lost ) continue
      held = true
      chan._nodedropped()
    }
    /* none, or the node is back already and has them (#nodeback) */
    if( !held ) return

    const timer = setTimeout( () => {
      this.#lostnodes.delete( lost )
      /* a copy: each channel leaves the map as it ends */
      for( const chan of [ ...channels.values() ] ) {
        if( chan.connection === lost ) chan._nodelost()
      }
    }, this.reconnectgrace )
    this.#lostnodes.set( lost, timer )
  }

  /**
   * A node told us who it is on ournode. Its channels on any earlier
   * connection, dropped (#nodelost) or not yet heard to have dropped, carry
   * on over this one.
   * @param { nodeconnection } ournode
   * @returns { void }
   */
  #nodeback( ournode ) {
    for( const [ lost, timer ] of this.#lostnodes ) {
      if( lost.instance !== ournode.instance ) continue
      this.#lostnodes.delete( lost )
      clearTimeout( timer )
    }

    for( const chan of channels.values() ) {
      const was = chan.connection
      if( !was || was === ournode || nodeconnectiontype.listen !== was.type ) continue
      if( was.instance === ournode.instance ) chan._nodeback( ournode )
    }
  }

  /**
   * Called when a node connects to us.
   * @private
   * @param { net.Socket } sock 
   */
  _onnewconnection( sock ) {

    /** @type { nodeconnection } */
    const ournode = {
      instance: uuidv4(), /* default - which will be overriden */
      sock,
      "rejectconnections": false,
      "status": {},
      "type": nodeconnectiontype.listen
    }

    sock.setKeepAlive( true, keepalivedelay )
    nodes.set( ournode.instance, ournode )

    /* A node that connected again under the same instance may have taken
       its place in nodes already (#nodeback). */
    const forget = () => {
      if( nodes.get( ournode.instance ) === ournode ) nodes.delete( ournode.instance )
    }

    sock.on( "close", () => {
      forget()
      this.#nodelost( ournode )
    } )

    sock.on( "error", function ( e ) {
      console.error( e )
      forget()
    } )

    const state = message.newstate()

    sock.on( "data", ( data ) => {
      message.parsemessage( state, data, ( receivedmsg ) => {
        /* Have we been told our node instance id */

        if( receivedmsg.status.instance ) {
          /* A node connects again only once its last connection has gone
             from its side, which we may not have heard yet: this connection
             takes that one's place (RTP-36). */
          if( nodes.get( receivedmsg.status.instance ) !== ournode ) {
            if( nodes.get( ournode.instance ) === ournode )
              nodes.delete( ournode.instance )

            ournode.instance = receivedmsg.status.instance 
            nodes.set( ournode.instance, ournode )

            if( receivedmsg.status )
              ournode.status = receivedmsg.status

            this.#nodeback( ournode )
          }
        }
        if( this._onnewconnectionpromise ) {
          this._onnewconnectionpromise()
          delete this._onnewconnectionpromise
        }

        if( undefined !== receivedmsg.id ) {
          if( channels.has( receivedmsg.id ) ) {
            const chan = channels.get( receivedmsg.id )
            chan._on( receivedmsg )
          }
        }
      } )
    } )
  }
}

/**
 * Server Interface. We are the central management server who needs to use remote RTP nodes as our work force. Use this to configure if we are listening for remote ndes to connect to us or we connect to remote nodes.
 * @alias server.interface
 */
class serverinterface {

  /**
   * @private
   * @type { rtpserver }
   */
  static _s

  /**
   * @hideconstructor
   */
  constructor() {
  }

  /**
   * @ignore
   * @returns { serverinterface }
   */
  static create() {
    return new serverinterface()
  }

  /**
   * @summary Get statistics
   * @returns { Object } stats
  */
  stats () {
    return {
      "nodecount": nodes.size
    }
  }

  /**
   * Returns a known list of nodes
   * @returns array< object >
   */
  nodes() {
    const nodesdesc = []

    for ( const [ , node ] of nodes.entries() ) {
      nodesdesc.push( {
        "instance": node.instance,
        "status": node.status
      } )
    }
  
    return nodesdesc
  }

  /**
   * Return underlying rtpserver object - mainly for testing
   * @returns { rtpserver }
   * @ignore
   */
  static get() {
    return serverinterface._s
  }

  /**
   * Listen for a remote node who wishes to connect to us.
   * @param { number } port 
   * @param { string } address 
   * @param { object } em 
   * @returns Promise< rtpserver >
   */
  async listen( port, address, em ) {

    if( serverinterface._s ) return serverinterface._s

    serverinterface._s = new rtpserver( port, address, em )
    await serverinterface._s.listen()

    return serverinterface._s
  }

  /**
   * When add node is called, we create a new connection for every (almost) channel we open to a node. This
   * is designed for using within a mesh network (for example docker) where multiple hosts might be behind
   * one listening host. When configured in this style, we connect to a node when openchannel is called.
   * @param { nodehost } node - object contain port and host
   * @returns { rtpserver }
   */
  addnode( node ) {
    if ( !serverinterface._s ) serverinterface._s = new rtpserver()

    node.instance = uuidv4()
    listeningnodes.push( node )
    return serverinterface._s
  }

  /**
   * Clean up after using remote nodes for us to connect to, switch back to local mode.
   * @returns { void }
   */
  clearnodes() {
    delete serverinterface._s
    listeningnodes = []
  }

  /**
   * 
   * @param { Array< nodehost > } nodes 
   */
  setnodes( nodes ) {
    listeningnodes = nodes
  }

  /**
   * 
   * @returns { Array< nodehost > }
   */
  getnodes() {
    return listeningnodes
  }

  /**
   * Remove our reference to server interface
   * @ignore
   */
  static _clear() {
    delete serverinterface._s
  }

  /**
   * Closes any listening ports and cleans up. Called after listen is called 
   * and you need to switch back to local.
   * @returns { Promise< void > }
   */
  static destroy() {
    return serverinterface._s.destroy()
  }
}

module.exports.rtpserver = rtpserver
module.exports.interface = serverinterface
